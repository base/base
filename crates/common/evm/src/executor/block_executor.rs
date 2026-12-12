//! Contains the block executor for base.

use alloc::{boxed::Box, vec::Vec};

use alloy_consensus::{Eip658Value, Header, Transaction, TransactionEnvelope, TxReceipt};
use alloy_eips::{Encodable2718, Typed2718};
use alloy_evm::{
    Database, Evm, FromRecoveredTx, FromTxWithEncoded, RecoveredTx,
    block::{
        BlockExecutionError, BlockExecutionResult, BlockExecutor, BlockValidationError,
        ExecutableTx, GasOutput, StateDB, SystemCaller,
        state_changes::post_block_balance_increments,
    },
    eth::{EthTxResult, receipt_builder::ReceiptBuilderCtx},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{DepositReceipt, Predeploys};
use base_common_flz::{flz_compress_len, tx_estimated_size_fjord_from_fastlz_size};
#[cfg(feature = "std")]
use base_execution_base_tx::IntrinsicGas;
use revm::{
    Database as _, DatabaseCommit,
    context::{Block, Cfg, result::ResultAndState},
    database::DatabaseCommitExt,
    primitives::hardfork::SpecId,
};

use crate::{
    BASE_TRANSACTION_TYPE, BaseBlockExecutionCtx, BaseBlockExecutionError, BaseReceiptBuilder,
    BaseTime, BaseTxEnv, BaseTxResult, DEPOSIT_TRANSACTION_TYPE, L1BlockInfo, SimulationEncoding,
    TxBaseCommittedPhases, canyon,
};

/// Block executor for Base.
#[derive(Debug)]
pub struct BaseBlockExecutor<Evm, R: BaseReceiptBuilder, Spec> {
    /// Spec.
    pub spec: Spec,
    /// Receipt builder.
    pub receipt_builder: R,
    /// Context for block execution.
    pub ctx: BaseBlockExecutionCtx,
    /// The EVM used by executor.
    pub evm: Evm,
    /// Receipts of executed transactions.
    pub receipts: Vec<R::Receipt>,
    /// Total gas used by executed transactions.
    pub gas_used: u64,
    /// DA footprint.
    ///
    /// This is only set for blocks post-Jovian activation.
    /// See [DA footprint block limit spec](https://github.com/ethereum-optimism/specs/blob/main/specs/protocol/jovian/exec-engine.md#da-footprint-block-limit)
    pub da_footprint_used: u64,
    /// Whether deposit transactions reserve gas against the block limit.
    pub deposit_gas_accounting: bool,
    /// Whether deposit receipts include the sender nonce.
    pub deposit_nonce_enabled: bool,
    /// Utility to call system smart contracts.
    pub system_caller: SystemCaller<Spec>,
}

impl<E, R, Spec> BaseBlockExecutor<E, R, Spec>
where
    E: Evm,
    R: BaseReceiptBuilder,
    Spec: Upgrades + Clone,
{
    /// Creates a new [`BaseBlockExecutor`].
    pub fn new(evm: E, ctx: BaseBlockExecutionCtx, spec: Spec, receipt_builder: R) -> Self {
        let [deposit_gas_accounting, deposit_nonce_enabled] = BaseFeature::activation_states(
            [BaseFeature::DepositGasAccounting, BaseFeature::DepositNonce],
            |feature| {
                spec.is_feature_active_at_timestamp(
                    feature,
                    evm.block().timestamp().saturating_to(),
                )
            },
        );
        Self {
            deposit_gas_accounting,
            deposit_nonce_enabled,
            evm,
            system_caller: SystemCaller::new(spec.clone()),
            spec,
            receipt_builder,
            receipts: Vec::new(),
            gas_used: 0,
            da_footprint_used: 0,
            ctx,
        }
    }
}

impl<E, R, Spec> BaseBlockExecutor<E, R, Spec>
where
    E: Evm<
            DB: Database + DatabaseCommit + StateDB,
            Tx: FromRecoveredTx<R::Transaction> + FromTxWithEncoded<R::Transaction> + BaseTxEnv,
            Spec: Into<SpecId>,
        >,
    R: BaseReceiptBuilder<Transaction: Transaction + Encodable2718, Receipt: TxReceipt>,
    Spec: Upgrades,
{
    /// Block gas the transaction may consume, reserved against the block gas
    /// limit before execution.
    ///
    /// For every transaction this is the declared `gas_limit`. A Base
    /// transaction additionally meters `payer_auth` *on top of* `gas_limit` (the
    /// payer reimburses its own authentication beyond the sender-signed limit),
    /// so that portion must be reserved in the block gas budget too. Reserving
    /// `gas_limit` alone could admit a transaction whose true consumption
    /// (`gas_limit + payer_auth`) pushes cumulative block gas over the limit.
    ///
    /// The payer authentication gas ([`IntrinsicGas::payer_auth_cost_of`])
    /// depends only on the payer field, so block building, validation and
    /// settlement all use the same value.
    #[cfg(feature = "std")]
    fn reserved_block_gas(tx_env: &E::Tx, gas_limit: u64) -> u64 {
        tx_env.base_tx_signed().map_or(gas_limit, |signed| {
            gas_limit.saturating_add(IntrinsicGas::payer_auth_cost_of(signed))
        })
    }

    /// `no_std` builds reject Base transaction execution outright (see `Evm::transact_raw`),
    /// so no payer authentication gas is metered on top of `gas_limit` and the
    /// reserved block gas is just the declared `gas_limit`.
    #[cfg(not(feature = "std"))]
    const fn reserved_block_gas(_tx_env: &E::Tx, gas_limit: u64) -> u64 {
        gas_limit
    }

    fn jovian_da_footprint_estimation(
        &mut self,
        tx_env: &mut E::Tx,
        tx: impl RecoveredTx<R::Transaction>,
    ) -> Result<u64, BlockExecutionError> {
        // Use the enveloped tx if it is non-empty, caching its FastLZ size so the L1 cost charged
        // during execution reuses it; otherwise (an `eth_simulateV1` call) size the encoding
        // priced as a signed transaction.
        let fastlz_size = tx_env
            .cache_encoded_bytes_fastlz_size()
            .unwrap_or_else(|| flz_compress_len(&tx.tx().simulation_encoded_2718()));
        let encoded =
            tx_estimated_size_fjord_from_fastlz_size(fastlz_size).saturating_div(1_000_000);

        // Load the L1 block contract into the cache. If the L1 block contract is not pre-loaded the
        // database will panic when trying to fetch the DA footprint gas scalar.
        self.evm.db_mut().basic(Predeploys::L1_BLOCK_INFO).map_err(BlockExecutionError::other)?;

        let da_footprint_gas_scalar = L1BlockInfo::fetch_da_footprint_gas_scalar(self.evm.db_mut())
            .map_err(BlockExecutionError::other)?
            .into();

        Ok(encoded.saturating_mul(da_footprint_gas_scalar))
    }
}

impl<E, R, Spec> BlockExecutor for BaseBlockExecutor<E, R, Spec>
where
    E: Evm<
            DB: Database + DatabaseCommit + StateDB,
            Tx: FromRecoveredTx<R::Transaction> + FromTxWithEncoded<R::Transaction> + BaseTxEnv,
            Spec: Into<SpecId>,
        >,
    R: BaseReceiptBuilder<
            Transaction: Transaction + Encodable2718 + TransactionEnvelope<TxType: Send + 'static>,
            Receipt: TxReceipt,
        >,
    Spec: Upgrades,
{
    type Transaction = R::Transaction;
    type Receipt = R::Receipt;
    type Evm = E;
    type Result = BaseTxResult<E::HaltReason, <R::Transaction as TransactionEnvelope>::TxType>;

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.system_caller.apply_blockhashes_contract_call(self.ctx.parent_hash, &mut self.evm)?;
        self.system_caller
            .apply_beacon_root_contract_call(self.ctx.parent_beacon_block_root, &mut self.evm)?;

        // Ensure that the create2deployer is force-deployed at the canyon transition. Base
        // blocks will always have at least a single transaction in them (the L1 info transaction),
        // so we can safely assume that this will always be triggered upon the transition and that
        // the above check for empty blocks will never be hit on Base chains.
        canyon::ensure_create2_deployer(
            &self.spec,
            self.evm.block().timestamp().saturating_to(),
            self.evm.db_mut(),
        )
        .map_err(BlockExecutionError::other)?;

        // Install BaseTime before transactions so the activation block's metadata deposit can
        // call it.
        BaseTime::ensure_predeploy(
            &self.spec,
            self.evm.block().timestamp().saturating_to(),
            self.evm.db_mut(),
        )
        .map_err(BlockExecutionError::other)?;

        // At the Everest (Base transactions) transition, plant a code stub on the code-less
        // enshrined system accounts (the 2D nonce manager) so the persistent state
        // the enshrined path writes to them is not reaped by EIP-161 end-of-block
        // state clearing.
        crate::everest::ensure_base_tx_system_accounts(
            &self.spec,
            self.evm.block().timestamp().saturating_to(),
            self.evm.db_mut(),
        )
        .map_err(BlockExecutionError::other)?;

        Ok(())
    }

    fn execute_transaction_without_commit(
        &mut self,
        tx: impl ExecutableTx<Self>,
    ) -> Result<Self::Result, BlockExecutionError> {
        let (mut tx_env, tx) = tx.into_parts();
        let is_deposit = tx.tx().ty() == DEPOSIT_TRANSACTION_TYPE;

        // `eth_simulateV1` executes unsigned calls with an empty envelope, which prices the L1
        // data fee and operator fee at zero. When fee charging is on (`validation=true`), price
        // them from the call's encoding as a signed transaction, as the pool and block execution
        // would. With fee charging disabled the envelope stays empty so the fee vaults are not
        // credited fees nobody paid.
        if !is_deposit
            && tx_env.encoded_bytes().is_some_and(|encoded| encoded.is_empty())
            && !self.evm.cfg_env().is_fee_charge_disabled()
        {
            tx_env =
                E::Tx::from_encoded_tx(tx.tx(), *tx.signer(), tx.tx().simulation_encoded_2718());
        }

        // The sum of the gas the transaction may consume, Tg, and the gas utilized in this block
        // prior, must be no greater than the block's gasLimit. For Base transactions the reserved
        // amount is `gas_limit + payer_auth`, since payer authentication is metered on top of the
        // declared gas_limit (see `reserved_block_gas`); for every other transaction it is
        // `gas_limit`.
        let reserved_gas = Self::reserved_block_gas(&tx_env, tx.tx().gas_limit());
        let block_available_gas = self.evm.block().gas_limit().saturating_sub(self.gas_used);
        if reserved_gas > block_available_gas && (self.deposit_gas_accounting || !is_deposit) {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: reserved_gas,
                block_available_gas,
            }
            .into());
        }

        let da_footprint_used = if self.spec.is_feature_active_at_timestamp(
            BaseFeature::DaFootprint,
            self.evm.block().timestamp().saturating_to(),
        ) && !is_deposit
        {
            let da_footprint_available =
                self.evm.block().gas_limit().saturating_sub(self.da_footprint_used);

            let tx_da_footprint = self.jovian_da_footprint_estimation(&mut tx_env, &tx)?;

            if tx_da_footprint > da_footprint_available {
                return Err(BlockExecutionError::Validation(BlockValidationError::Other(
                    Box::new(BaseBlockExecutionError::TransactionDaFootprintAboveGasLimit {
                        transaction_da_footprint: tx_da_footprint,
                        available_block_da_footprint: da_footprint_available,
                    }),
                )));
            }

            tx_da_footprint
        } else {
            0
        };

        // Execute transaction and return the result
        let result = self.evm.transact(tx_env).map_err(|err| {
            let hash = tx.tx().trie_hash();
            BlockExecutionError::evm(err, hash)
        })?;
        let base_tx_committed_phases =
            if tx.tx().ty() == BASE_TRANSACTION_TYPE { TxBaseCommittedPhases::take() } else { 0 };

        // Fetch the depositor account from the database for the deposit nonce.
        // This *only* needs to be done post-Regolith for deposit transactions.
        let depositor = (self.deposit_nonce_enabled && is_deposit)
            .then(|| self.evm.db_mut().basic(*tx.signer()).map(|acc| acc.unwrap_or_default()))
            .transpose()
            .map_err(BlockExecutionError::other)?;

        Ok(BaseTxResult {
            inner: EthTxResult {
                result,
                blob_gas_used: da_footprint_used,
                tx_type: tx.tx().tx_type(),
            },
            is_deposit,
            sender: *tx.signer(),
            depositor,
            base_tx_committed_phases,
        })
    }

    fn commit_transaction(&mut self, output: Self::Result) -> GasOutput {
        let BaseTxResult {
            inner: EthTxResult { result: ResultAndState { result, state }, blob_gas_used, tx_type },
            is_deposit,
            sender: _,
            depositor,
            base_tx_committed_phases,
        } = output;

        let tx_gas_used = result.tx_gas_used();
        let state_gas_used = result.gas().block_state_gas_used();

        self.gas_used += tx_gas_used;

        if self.spec.is_feature_active_at_timestamp(
            BaseFeature::DaFootprint,
            self.evm.block().timestamp().saturating_to(),
        ) && !is_deposit
        {
            self.da_footprint_used = self.da_footprint_used.saturating_add(blob_gas_used);
        }

        self.receipts.push(
            match self.receipt_builder.build_receipt(
                ReceiptBuilderCtx {
                    tx_type,
                    result,
                    cumulative_gas_used: self.gas_used,
                    evm: &self.evm,
                    state: &state,
                },
                base_tx_committed_phases,
            ) {
                Ok(receipt) => receipt,
                Err(ctx) => {
                    let receipt = alloy_consensus::Receipt {
                        status: Eip658Value::Eip658(ctx.result.is_success()),
                        cumulative_gas_used: ctx.cumulative_gas_used,
                        logs: ctx.result.into_logs(),
                    };

                    self.receipt_builder.build_deposit_receipt(DepositReceipt {
                        inner: receipt,
                        deposit_nonce: depositor.map(|account| account.nonce),
                        deposit_receipt_version: (is_deposit
                            && self.spec.is_feature_active_at_timestamp(
                                BaseFeature::DepositReceiptVersion,
                                self.evm.block().timestamp().saturating_to(),
                            ))
                        .then_some(1),
                    })
                }
            },
        );

        self.evm.db_mut().commit(state);

        GasOutput::with_state_gas(tx_gas_used, state_gas_used)
    }

    fn finish(
        mut self,
    ) -> Result<(Self::Evm, BlockExecutionResult<R::Receipt>), BlockExecutionError> {
        let balance_increments =
            post_block_balance_increments::<Header>(&self.spec, self.evm.block(), &[], None);

        self.evm
            .db_mut()
            .increment_balances(balance_increments)
            .map_err(|_| BlockValidationError::IncrementBalanceFailed)?;

        let legacy_gas_used =
            self.receipts.last().map(|r| r.cumulative_gas_used()).unwrap_or_default();

        Ok((
            self.evm,
            BlockExecutionResult {
                receipts: self.receipts,
                requests: Default::default(),
                gas_used: legacy_gas_used,
                blob_gas_used: self.da_footprint_used,
            },
        ))
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        &mut self.evm
    }

    fn evm(&self) -> &Self::Evm {
        &self.evm
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};

    use alloy_consensus::{Sealed, SignableTransaction, TxLegacy, transaction::Recovered};
    use alloy_eips::eip2718::WithEncoded;
    use alloy_evm::{
        EvmEnv, EvmFactory, ToTxEnv, block::BlockExecutorFactory, precompiles::PrecompilesMap,
    };
    use alloy_hardforks::ForkCondition;
    use alloy_primitives::{
        Address, B256, Bytes, Signature, TxKind, U256, address, bytes, keccak256, uint,
    };
    use base_common_chains::{BaseUpgradeExt, ChainUpgrades};
    use base_common_consensus::{
        BaseTxEnvelope, Call, Predeploys, TxBase, TxBaseConstants, TxBaseSigned, TxDeposit,
    };
    use base_common_genesis::BaseUpgrade;
    use k256::ecdsa::SigningKey;
    use revm::{
        Context,
        bytecode::Bytecode,
        context::BlockEnv,
        database::{CacheDB, EmptyDB, InMemoryDB},
        inspector::NoOpInspector,
        primitives::HashMap,
        state::AccountInfo,
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        AlloyReceiptBuilder, BaseBlockExecutorFactory, BaseEvm, BaseEvmFactory, BaseSpecId,
        Builder, DefaultBase, L1BlockInfo,
    };

    #[test]
    fn test_with_encoded() {
        let executor_factory = BaseBlockExecutorFactory::new(
            AlloyReceiptBuilder::default(),
            ChainUpgrades::mainnet(),
            BaseEvmFactory::default(),
        );
        let mut db =
            revm::database::State::builder().with_database(CacheDB::<EmptyDB>::default()).build();
        let evm = executor_factory.evm_factory().create_evm(&mut db, EvmEnv::default());
        let mut executor = executor_factory.create_executor(evm, BaseBlockExecutionCtx::default());
        let tx = Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(TxLegacy::default().into_signed(Signature::new(
                Default::default(),
                Default::default(),
                Default::default(),
            ))),
            Address::ZERO,
        );
        let tx_with_encoded = WithEncoded::new(tx.encoded_2718().into(), tx.clone());

        // make sure we can use both `WithEncoded` and transaction itself as inputs.
        let _ = executor.execute_transaction(&tx);
        let _ = executor.execute_transaction(&tx_with_encoded);
    }

    const SENDER_BALANCE: U256 = uint!(400_000_000_U256);

    fn prepare_jovian_db(da_footprint_gas_scalar: u16) -> revm::database::State<InMemoryDB> {
        const L1_BASE_FEE: U256 = uint!(1_U256);
        const L1_BLOB_BASE_FEE: U256 = uint!(2_U256);
        const L1_BASE_FEE_SCALAR: u64 = 3;
        const L1_BLOB_BASE_FEE_SCALAR: u64 = 4;
        const L1_FEE_SCALARS: U256 = U256::from_limbs([
            0,
            (L1_BASE_FEE_SCALAR << (64 - L1BlockInfo::BASE_FEE_SCALAR_OFFSET * 2))
                | L1_BLOB_BASE_FEE_SCALAR,
            0,
            0,
        ]);
        const OPERATOR_FEE_SCALAR: u8 = 5;
        const OPERATOR_FEE_CONST: u8 = 6;
        let da_footprint_gas_scalar_bytes = da_footprint_gas_scalar.to_be_bytes();
        let mut operator_fee_and_da_footprint = [0u8; 32];
        operator_fee_and_da_footprint[31] = OPERATOR_FEE_CONST;
        operator_fee_and_da_footprint[23] = OPERATOR_FEE_SCALAR;
        operator_fee_and_da_footprint[19] = da_footprint_gas_scalar_bytes[1];
        operator_fee_and_da_footprint[18] = da_footprint_gas_scalar_bytes[0];
        let operator_fee_and_da_footprint_u256 = U256::from_be_bytes(operator_fee_and_da_footprint);

        let mut db = revm::database::State::builder().with_database(InMemoryDB::default()).build();

        db.insert_account_with_storage(
            Predeploys::L1_BLOCK_INFO,
            Default::default(),
            HashMap::from_iter([
                (L1BlockInfo::L1_BASE_FEE_SLOT, L1_BASE_FEE),
                (L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT, L1_FEE_SCALARS),
                (L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT, L1_BLOB_BASE_FEE),
                (L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT, operator_fee_and_da_footprint_u256),
            ]),
        );

        db.insert_account(
            Address::ZERO,
            AccountInfo { balance: SENDER_BALANCE, ..Default::default() },
        );

        db
    }

    fn build_executor<'a>(
        db: &'a mut revm::database::State<InMemoryDB>,
        receipt_builder: &'a AlloyReceiptBuilder,
        base_chain_upgrades: &'a ChainUpgrades,
        gas_limit: u64,
        jovian_timestamp: u64,
    ) -> BaseBlockExecutor<
        BaseEvm<&'a mut revm::database::State<InMemoryDB>, NoOpInspector, PrecompilesMap>,
        &'a AlloyReceiptBuilder,
        &'a ChainUpgrades,
    > {
        let ctx = Context::base()
            .with_db(db)
            .with_chain(L1BlockInfo {
                l2_block: Some(U256::from(1u64)),
                operator_fee_scalar: Some(U256::from(2)),
                operator_fee_constant: Some(U256::from(50)),
                ..Default::default()
            })
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(jovian_timestamp),
                gas_limit,
                ..Default::default()
            })
            .modify_cfg_chained(|cfg| cfg.spec = BaseSpecId::new(BaseUpgrade::Jovian));

        let evm = ctx.build_with_inspector(NoOpInspector {});

        BaseBlockExecutor::new(
            evm,
            BaseBlockExecutionCtx::default(),
            base_chain_upgrades,
            receipt_builder,
        )
    }

    #[test]
    fn test_jovian_da_footprint_estimation() {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 7;
        const GAS_LIMIT: u64 = 100_000;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;

        let mut db = prepare_jovian_db(DA_FOOTPRINT_GAS_SCALAR);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );

        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            GAS_LIMIT,
            JOVIAN_TIMESTAMP,
        );

        let tx_inner = TxLegacy { gas_limit: GAS_LIMIT, ..Default::default() };

        let tx = Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(tx_inner.into_signed(Signature::new(
                Default::default(),
                Default::default(),
                Default::default(),
            ))),
            Address::ZERO,
        );
        let mut tx_env = tx.to_tx_env();

        assert!(executor.da_footprint_used == 0);

        let expected_da_footprint =
            executor.jovian_da_footprint_estimation(&mut tx_env, &tx).unwrap();

        // The FastLZ size is cached on the transaction env for the L1 cost charged at execution.
        assert_eq!(
            tx_env.enveloped_tx_fastlz_size,
            Some(base_common_flz::flz_compress_len(&tx.encoded_2718()))
        );

        // make sure we can use both `WithEncoded` and transaction itself as inputs.
        let res = executor.execute_transaction(&tx);
        assert!(res.is_ok());

        assert!(executor.da_footprint_used == expected_da_footprint);
    }

    #[test]
    fn test_jovian_da_footprint_estimation_out_of_gas() {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 7;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;
        const GAS_LIMIT: u64 = 100;

        let mut db = prepare_jovian_db(DA_FOOTPRINT_GAS_SCALAR);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );

        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            GAS_LIMIT,
            JOVIAN_TIMESTAMP,
        );

        let tx_inner = TxLegacy { gas_limit: GAS_LIMIT, ..Default::default() };

        let tx = Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(tx_inner.into_signed(Signature::new(
                Default::default(),
                Default::default(),
                Default::default(),
            ))),
            Address::ZERO,
        );
        let mut tx_env = tx.to_tx_env();

        assert!(executor.da_footprint_used == 0);

        let expected_da_footprint =
            executor.jovian_da_footprint_estimation(&mut tx_env, &tx).unwrap();

        // make sure we can use both `WithEncoded` and transaction itself as inputs.
        let res = executor.execute_transaction(&tx);
        assert!(res.is_err());
        let err = res.unwrap_err();
        match err {
            BlockExecutionError::Validation(BlockValidationError::Other(err)) => {
                assert_eq!(
                    err.to_string(),
                    BaseBlockExecutionError::TransactionDaFootprintAboveGasLimit {
                        transaction_da_footprint: expected_da_footprint,
                        available_block_da_footprint: GAS_LIMIT,
                    }
                    .to_string(),
                );
            }
            _ => panic!("expected TransactionDaFootprintAboveGasLimit error"),
        }
    }

    #[test]
    fn test_jovian_da_footprint_estimation_maxed_out_da_footprint() {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 2000;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;
        const GAS_LIMIT: u64 = 200_000;

        let mut db = prepare_jovian_db(DA_FOOTPRINT_GAS_SCALAR);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );

        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            GAS_LIMIT,
            JOVIAN_TIMESTAMP,
        );

        let tx_inner = TxLegacy { gas_limit: GAS_LIMIT, ..Default::default() };

        let tx = Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(tx_inner.into_signed(Signature::new(
                Default::default(),
                Default::default(),
                Default::default(),
            ))),
            Address::ZERO,
        );
        let mut tx_env = tx.to_tx_env();

        assert!(executor.da_footprint_used == 0);

        let expected_da_footprint =
            executor.jovian_da_footprint_estimation(&mut tx_env, &tx).unwrap();

        // make sure we can use both `WithEncoded` and transaction itself as inputs.
        let gas_used_tx = executor.execute_transaction(&tx).expect("failed to execute transaction");

        // The gas used when executing the transaction should be the legacy value...
        assert!(gas_used_tx.tx_gas_used() < expected_da_footprint);

        // The gas used when finishing the executor should be the DA footprint since this is higher
        // than the legacy gas used and jovian is active...
        let (_, result) = executor.finish().expect("failed to finish executor");
        assert_eq!(result.blob_gas_used, expected_da_footprint);
        assert_eq!(result.gas_used, gas_used_tx.tx_gas_used());
        assert!(result.blob_gas_used > result.gas_used);
    }

    /// Whether the EVM charges fees, as `eth_simulateV1` selects with its `validation` flag.
    #[derive(Clone, Copy, Debug)]
    enum FeeCharge {
        Enabled,
        Disabled,
    }

    /// Balances after executing a large legacy transaction.
    #[derive(Debug)]
    struct LargeLegacyTxOutcome {
        blob_gas_used: u64,
        sender_balance: U256,
        l1_fee_vault_balance: U256,
        operator_fee_vault_balance: U256,
    }

    /// Sender balance large enough to also cover the L1 data fee and operator fee at a
    /// non-trivial L1 base fee, so the fixture exercises a real charge.
    const L1_AFFORDING_BALANCE: U256 = uint!(1_000_000_000_000_000_000_000_U256);

    fn execute_large_legacy_tx(
        empty_envelope: bool,
        block_gas_limit: u64,
        fee_charge: FeeCharge,
    ) -> Result<LargeLegacyTxOutcome, BlockExecutionError> {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 400;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;

        let mut db = prepare_jovian_db(DA_FOOTPRINT_GAS_SCALAR);
        db.insert_account(
            Address::ZERO,
            AccountInfo { balance: L1_AFFORDING_BALANCE, ..Default::default() },
        );
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );
        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            block_gas_limit,
            JOVIAN_TIMESTAMP,
        );
        // A priced L1 chain, as a real block carries, so the L1 data fee is far above the
        // fixture's otherwise sub-wei fee; the operator fee stays as the fixture sets it.
        executor.evm.ctx_mut().chain.l1_base_fee = U256::from(1_000_000_000_000_000u128);
        executor.evm.ctx_mut().chain.l1_base_fee_scalar = U256::from(3u64);
        executor.evm.ctx_mut().chain.l1_blob_base_fee = Some(U256::from(2u64));
        executor.evm.ctx_mut().chain.l1_blob_base_fee_scalar = Some(U256::from(4u64));

        let input: Bytes = (0..64u8).flat_map(|i| keccak256([i]).0).collect();
        let tx_inner = TxLegacy { gas_limit: 100_000, input, ..Default::default() };
        // A block carries the transaction signed for real; `eth_simulateV1` builds it unsigned,
        // with a zero signature, and passes an empty envelope.
        let signature = if empty_envelope {
            Signature::new(Default::default(), Default::default(), false)
        } else {
            let key = SigningKey::from_slice(&[0x22; 32]).expect("valid key");
            let (sig, recovery_id) =
                key.sign_prehash_recoverable(tx_inner.signature_hash().as_slice()).expect("signs");
            Signature::from_signature_and_parity(sig, recovery_id.is_y_odd())
        };
        // The sender is fixed rather than recovered, so both runs debit the same funded account.
        let tx = Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(tx_inner.into_signed(signature)),
            Address::ZERO,
        );

        executor.evm.ctx_mut().cfg.disable_fee_charge = matches!(fee_charge, FeeCharge::Disabled);

        let output = if empty_envelope {
            executor.execute_transaction_without_commit(WithEncoded::new(Bytes::new(), tx))?
        } else {
            executor.execute_transaction_without_commit(tx)?
        };
        let state = &output.inner.result.state;
        let sender_balance = state[&Address::ZERO].info.balance;
        let vault_balance =
            |vault| state.get(&vault).map_or(U256::ZERO, |account| account.info.balance);
        let l1_fee_vault_balance = vault_balance(Predeploys::L1_FEE_VAULT);
        let operator_fee_vault_balance = vault_balance(Predeploys::OPERATOR_FEE_VAULT);
        executor.commit_transaction(output);
        let (_, result) = executor.finish()?;
        Ok(LargeLegacyTxOutcome {
            blob_gas_used: result.blob_gas_used,
            sender_balance,
            l1_fee_vault_balance,
            operator_fee_vault_balance,
        })
    }

    /// With fee charging on (`eth_simulateV1` with `validation=true`), an unsigned call with an
    /// empty envelope is priced like the signed transaction: same DA footprint, sender debit and
    /// fee vault credits as block execution of the transaction signed for real.
    #[test]
    fn test_empty_envelope_with_fee_charge_matches_recovered() {
        const BLOCK_GAS_LIMIT: u64 = 30_000_000;

        let recovered =
            execute_large_legacy_tx(false, BLOCK_GAS_LIMIT, FeeCharge::Enabled).unwrap();
        let empty_envelope =
            execute_large_legacy_tx(true, BLOCK_GAS_LIMIT, FeeCharge::Enabled).unwrap();

        assert!(recovered.sender_balance < L1_AFFORDING_BALANCE);
        assert!(recovered.l1_fee_vault_balance > U256::ZERO);
        assert!(recovered.operator_fee_vault_balance > U256::ZERO);
        assert_eq!(empty_envelope.blob_gas_used, recovered.blob_gas_used);
        assert_eq!(empty_envelope.sender_balance, recovered.sender_balance);
        assert_eq!(empty_envelope.l1_fee_vault_balance, recovered.l1_fee_vault_balance);
        assert_eq!(empty_envelope.operator_fee_vault_balance, recovered.operator_fee_vault_balance);
    }

    /// With fee charging disabled (`eth_simulateV1` with `validation=false`), an empty envelope
    /// charges the sender nothing and credits the fee vaults nothing, while the DA footprint is
    /// still sized from the encoded transaction.
    #[test]
    fn test_empty_envelope_without_fee_charge_charges_nothing() {
        const BLOCK_GAS_LIMIT: u64 = 30_000_000;

        let recovered =
            execute_large_legacy_tx(false, BLOCK_GAS_LIMIT, FeeCharge::Enabled).unwrap();
        let empty_envelope =
            execute_large_legacy_tx(true, BLOCK_GAS_LIMIT, FeeCharge::Disabled).unwrap();

        assert_eq!(empty_envelope.blob_gas_used, recovered.blob_gas_used);
        assert_eq!(empty_envelope.sender_balance, L1_AFFORDING_BALANCE);
        assert_eq!(empty_envelope.l1_fee_vault_balance, U256::ZERO);
        assert_eq!(empty_envelope.operator_fee_vault_balance, U256::ZERO);
    }

    #[rstest]
    fn test_jovian_da_footprint_over_limit_rejected(#[values(false, true)] empty_envelope: bool) {
        let err = execute_large_legacy_tx(empty_envelope, 200_000, FeeCharge::Enabled).unwrap_err();
        assert!(matches!(
            err,
            BlockExecutionError::Validation(BlockValidationError::Other(ref inner))
                if matches!(
                    inner.downcast_ref::<BaseBlockExecutionError>(),
                    Some(BaseBlockExecutionError::TransactionDaFootprintAboveGasLimit { .. })
                )
        ));
    }

    /// Builds a signed Base transaction with the given `gas_limit`. When
    /// `with_payer` is set, a distinct payer is named with a resolvable k1 payer
    /// auth blob (`K1_AUTHENTICATOR || sig`), so `payer_auth` is non-zero.
    fn signed_base_tx(gas_limit: u64, with_payer: bool) -> TxBaseSigned {
        let payer_auth = if with_payer {
            let mut blob = vec![];
            blob.extend_from_slice(TxBaseConstants::K1_AUTHENTICATOR.as_slice());
            blob.extend_from_slice(&[0u8; 65]);
            Bytes::from(blob)
        } else {
            Bytes::new()
        };
        let tx = TxBase {
            gas_limit,
            payer: with_payer.then(|| Address::with_last_byte(0x11)),
            ..Default::default()
        };
        TxBaseSigned::new(tx, Bytes::new(), payer_auth)
    }

    /// The block gas reservation for a Base transaction must include
    /// `payer_auth` on top of the declared `gas_limit`: a transaction that fits
    /// on `gas_limit` alone is still rejected when `gas_limit + payer_auth`
    /// exceeds the available block gas.
    #[test]
    fn base_tx_block_gas_reservation_includes_payer_auth() {
        const GAS_LIMIT: u64 = 100_000;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;

        let signed = signed_base_tx(GAS_LIMIT, true);
        let payer_auth = IntrinsicGas::payer_auth_cost_of(&signed);
        assert!(payer_auth > 0, "payer auth must be metered on top of gas_limit");

        // Block admits `gas_limit` alone but not `gas_limit + payer_auth`.
        let block_gas_limit = GAS_LIMIT + payer_auth - 1;

        let mut db = prepare_jovian_db(0);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );
        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            block_gas_limit,
            JOVIAN_TIMESTAMP,
        );

        let tx =
            Recovered::new_unchecked(BaseTxEnvelope::Base(signed), Address::with_last_byte(0x22));
        let err = executor.execute_transaction(&tx).expect_err("reservation must reject");
        match err {
            BlockExecutionError::Validation(
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit,
                    block_available_gas,
                },
            ) => {
                assert_eq!(transaction_gas_limit, GAS_LIMIT + payer_auth);
                assert_eq!(block_available_gas, block_gas_limit);
            }
            other => panic!("expected TransactionGasLimitMoreThanAvailableBlockGas, got {other:?}"),
        }
    }

    /// A self-paying Base transaction meters no `payer_auth`, so its
    /// reservation is exactly `gas_limit`: it must not be rejected by the block
    /// gas pre-check when the block admits its declared `gas_limit`.
    #[test]
    fn self_pay_base_tx_block_gas_reservation_is_gas_limit() {
        const GAS_LIMIT: u64 = 100_000;
        const JOVIAN_TIMESTAMP: u64 = 1746806402;

        let signed = signed_base_tx(GAS_LIMIT, false);
        assert_eq!(
            IntrinsicGas::payer_auth_cost_of(&signed),
            0,
            "self-pay meters no payer authentication",
        );

        let mut db = prepare_jovian_db(0);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );
        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            GAS_LIMIT,
            JOVIAN_TIMESTAMP,
        );

        let tx =
            Recovered::new_unchecked(BaseTxEnvelope::Base(signed), Address::with_last_byte(0x22));
        // Execution itself may fail for this synthetic transaction, but the block
        // gas pre-check must not: reserving exactly `gas_limit` fits the block.
        if let Err(BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. },
        )) = executor.execute_transaction(&tx)
        {
            panic!("self-pay transaction must not be rejected by the block gas pre-check");
        }
    }

    /// The committed phase count of a Base transaction travels with its execution result, so
    /// a receipt built on a different thread from the one that executed the transaction (as in a
    /// split execute-on-worker, commit-on-coordinator pipeline) still sees it.
    #[test]
    fn base_tx_committed_phases_survive_execution_on_another_thread() {
        const CHAIN_ID: u64 = 8453;
        const TIMESTAMP: u64 = 1_000;
        const BLOCK_GAS_LIMIT: u64 = 30_000_000;
        const BASE_FEE: u64 = 1_000_000_000;
        let ok_target = address!("0x00000000000000000000000000000000000000c1");
        let reverter = address!("0x00000000000000000000000000000000000000c2");

        let key = SigningKey::from_slice(&[0x33; 32]).expect("valid key");
        let point = key.verifying_key().to_encoded_point(false);
        let sender = Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..]);

        let tx = TxBase {
            chain_id: CHAIN_ID,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 5_000_000_000,
            gas_limit: 1_000_000,
            calls: vec![
                vec![Call { to: ok_target, value: U256::ZERO, data: Bytes::new() }],
                vec![Call { to: reverter, value: U256::ZERO, data: Bytes::new() }],
            ],
            ..Default::default()
        };
        let (signature, recid) =
            key.sign_prehash_recoverable(tx.sender_signature_hash().as_slice()).expect("sign");
        let mut sender_auth = signature.to_bytes().to_vec();
        sender_auth.push(recid.to_byte() + 27);
        let signed = TxBaseSigned::new(tx, Bytes::from(sender_auth), Bytes::new());

        // The executor is not `Send`, so the worker owns its own state and executor, as a
        // parallel-execution worker would, and hands only the result back.
        let tx = Recovered::new_unchecked(BaseTxEnvelope::Base(signed), sender);
        let result = std::thread::spawn(move || {
            let mut db =
                revm::database::State::builder().with_database(InMemoryDB::default()).build();
            db.insert_account(
                sender,
                AccountInfo {
                    balance: U256::from(10u64).pow(U256::from(18u64)),
                    ..Default::default()
                },
            );
            // PUSH1 0, PUSH1 0, REVERT
            let revert_code = bytes!("60006000fd");
            db.insert_account(
                reverter,
                AccountInfo {
                    code_hash: keccak256(&revert_code),
                    code: Some(Bytecode::new_raw(revert_code)),
                    ..Default::default()
                },
            );

            let evm = Context::base()
                .with_db(&mut db)
                .with_block(BlockEnv {
                    number: U256::from(1u64),
                    timestamp: U256::from(TIMESTAMP),
                    gas_limit: BLOCK_GAS_LIMIT,
                    basefee: BASE_FEE,
                    ..Default::default()
                })
                .modify_cfg_chained(|cfg| {
                    cfg.spec = BaseSpecId::new(BaseUpgrade::Everest);
                    cfg.chain_id = CHAIN_ID;
                })
                .build_with_inspector(NoOpInspector {});
            let receipt_builder = AlloyReceiptBuilder::default();
            let chain_upgrades = ChainUpgrades::mainnet();
            let mut executor = BaseBlockExecutor::new(
                evm,
                BaseBlockExecutionCtx::default(),
                &chain_upgrades,
                &receipt_builder,
            );
            executor.execute_transaction_without_commit(&tx)
        })
        .join()
        .expect("execution thread panicked")
        .expect("Base transaction is included");

        assert_eq!(result.base_tx_committed_phases, 1);
    }

    // ---- Gas-limit billing (BaseFeature::GasLimitBilling) ----

    /// The gas-limit billing block fixture: a `GAS_LIMIT_BILLING_BLOCK_GAS` block filled with
    /// `GAS_LIMIT_BILLING_TX_GAS` transactions that each use only a plain transfer's 21k gas.
    const GAS_LIMIT_BILLING_TX_GAS: u64 = 100_000;
    const GAS_LIMIT_BILLING_BLOCK_GAS: u64 = 250_000;
    const GAS_LIMIT_BILLING_RECIPIENT: Address = Address::repeat_byte(0xaa);
    /// Metered gas of a plain value transfer.
    const TRANSFER_GAS: u64 = 21_000;

    /// A deposit from the pre-funded zero address with the fixture's gas limit.
    fn gas_limit_billing_deposit() -> Recovered<BaseTxEnvelope> {
        let tx = TxDeposit {
            source_hash: B256::repeat_byte(0xd0),
            from: Address::ZERO,
            to: TxKind::Call(GAS_LIMIT_BILLING_RECIPIENT),
            gas_limit: GAS_LIMIT_BILLING_TX_GAS,
            ..Default::default()
        };
        Recovered::new_unchecked(
            BaseTxEnvelope::Deposit(Sealed::new_unchecked(tx, B256::repeat_byte(0xd1))),
            Address::ZERO,
        )
    }

    /// A zero-priced legacy transfer from the pre-funded zero address with `nonce` and the
    /// fixture's gas limit.
    fn gas_limit_billing_transfer(nonce: u64) -> Recovered<BaseTxEnvelope> {
        let tx = TxLegacy {
            nonce,
            gas_limit: GAS_LIMIT_BILLING_TX_GAS,
            to: TxKind::Call(GAS_LIMIT_BILLING_RECIPIENT),
            ..Default::default()
        };
        Recovered::new_unchecked(
            BaseTxEnvelope::Legacy(tx.into_signed(Signature::new(
                Default::default(),
                Default::default(),
                Default::default(),
            ))),
            Address::ZERO,
        )
    }

    /// What the block executor recorded after filling a block under gas-limit billing or not.
    #[derive(Debug, PartialEq, Eq)]
    struct BlockGasAccounting {
        /// `GasOutput::tx_gas_used` of each accepted transaction, as handed to payload builders.
        charged: Vec<u64>,
        /// Each receipt's `cumulative_gas_used`.
        cumulative: Vec<u64>,
        /// The executor's running total, which becomes the header `gas_used`.
        header_gas_used: u64,
        /// Whether the last transfer was admitted.
        last_transfer_fits: bool,
    }

    /// Executes a deposit followed by three transfers, every one declaring
    /// `GAS_LIMIT_BILLING_TX_GAS`, into a `GAS_LIMIT_BILLING_BLOCK_GAS` block at `upgrade`.
    fn fill_block_under(upgrade: BaseUpgrade) -> BlockGasAccounting {
        const JOVIAN_TIMESTAMP: u64 = 1746806402;

        let mut db = prepare_jovian_db(0);
        let base_chain_upgrades = ChainUpgrades::new(
            BaseUpgrade::mainnet()
                .into_iter()
                .chain(vec![(BaseUpgrade::Jovian, ForkCondition::Timestamp(JOVIAN_TIMESTAMP))]),
        );
        let receipt_builder = AlloyReceiptBuilder::default();
        let mut executor = build_executor(
            &mut db,
            &receipt_builder,
            &base_chain_upgrades,
            GAS_LIMIT_BILLING_BLOCK_GAS,
            JOVIAN_TIMESTAMP,
        );
        executor.evm.ctx_mut().cfg.spec = BaseSpecId::new(upgrade);

        let mut charged = Vec::new();
        let mut last_transfer_fits = true;
        // The deposit bumps the sender's nonce (Regolith deposit nonces), so transfers start at 1.
        let txs = core::iter::once(gas_limit_billing_deposit())
            .chain((1..=3).map(gas_limit_billing_transfer));
        for (index, tx) in txs.enumerate() {
            match executor.execute_transaction(&tx) {
                Ok(gas_output) => charged.push(gas_output.tx_gas_used()),
                Err(BlockExecutionError::Validation(
                    BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                        transaction_gas_limit,
                        block_available_gas,
                    },
                )) => {
                    assert_eq!(index, 3, "only the last transfer may be refused");
                    assert_eq!(transaction_gas_limit, GAS_LIMIT_BILLING_TX_GAS);
                    assert_eq!(
                        block_available_gas,
                        GAS_LIMIT_BILLING_BLOCK_GAS - executor.gas_used
                    );
                    last_transfer_fits = false;
                }
                Err(err) => panic!("unexpected execution error: {err:?}"),
            }
        }
        BlockGasAccounting {
            charged,
            cumulative: executor
                .receipts
                .iter()
                .map(|receipt| receipt.cumulative_gas_used())
                .collect(),
            header_gas_used: executor.gas_used,
            last_transfer_fits,
        }
    }

    /// Before the feature a block is charged what its transactions consume: a deposit and three
    /// 100k-limit transfers using 21k each fit a 250k block with room to spare.
    #[test]
    fn pre_gas_limit_billing_block_gas_accounts_metered_usage() {
        assert_eq!(
            fill_block_under(BaseUpgrade::Jovian),
            BlockGasAccounting {
                charged: vec![TRANSFER_GAS; 4],
                cumulative: vec![
                    TRANSFER_GAS,
                    2 * TRANSFER_GAS,
                    3 * TRANSFER_GAS,
                    4 * TRANSFER_GAS
                ],
                header_gas_used: 4 * TRANSFER_GAS,
                last_transfer_fits: true,
            }
        );
    }

    /// With the feature on, a non-deposit transaction is charged its full declared `gas_limit`
    /// against the block while the deposit keeps its metered gas: the `GasOutput` handed to the
    /// payload builder, each receipt's `cumulative_gas_used` and the executor's `gas_used` (the
    /// header's) all carry the reserved gas, so the block is full after two transfers and the
    /// third is refused before it executes. A block's fullness follows from gas limits alone.
    #[test]
    fn gas_limit_billing_block_gas_accounts_reserved_gas() {
        const AFTER_DEPOSIT: u64 = TRANSFER_GAS;
        const AFTER_FIRST_TRANSFER: u64 = AFTER_DEPOSIT + GAS_LIMIT_BILLING_TX_GAS;
        const AFTER_SECOND_TRANSFER: u64 = AFTER_FIRST_TRANSFER + GAS_LIMIT_BILLING_TX_GAS;
        // The third transfer fits by metered gas but not by its declared limit.
        const {
            assert!(AFTER_SECOND_TRANSFER + GAS_LIMIT_BILLING_TX_GAS > GAS_LIMIT_BILLING_BLOCK_GAS);
            assert!(AFTER_SECOND_TRANSFER + TRANSFER_GAS <= GAS_LIMIT_BILLING_BLOCK_GAS);
        }

        assert_eq!(
            fill_block_under(BaseUpgrade::Everest),
            BlockGasAccounting {
                charged: vec![TRANSFER_GAS, GAS_LIMIT_BILLING_TX_GAS, GAS_LIMIT_BILLING_TX_GAS],
                cumulative: vec![AFTER_DEPOSIT, AFTER_FIRST_TRANSFER, AFTER_SECOND_TRANSFER],
                header_gas_used: AFTER_SECOND_TRANSFER,
                last_transfer_fits: false,
            }
        );
    }
}
