use std::{
    collections::VecDeque,
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use alloy_consensus::{BlockHeader, Transaction, constants::KECCAK_EMPTY};
use alloy_primitives::{B256, Sealable, U256};
use base_common_chains::{BaseFeature, BaseUpgrade, Upgrades};
use base_common_evm::{BaseSpecId, L1BlockInfo};
use base_common_genesis::DaFootprintGasScalarUpdate;
use evm2::ethereum::eip8141::FrameGas;
use parking_lot::RwLock;
use reth_chainspec::ChainSpecProvider;
use reth_evm::{ConfigureEvm, EvmEnv};
use reth_primitives_traits::{
    Block, BlockBody, BlockTy, GotExpected, HeaderTy, SealedBlock,
    transaction::error::InvalidTransactionError,
};
use reth_storage_api::{AccountInfoReader, BlockReaderIdExt, StateProviderFactory};
use reth_transaction_pool::{
    EthPoolTransaction, EthTransactionValidator, TransactionOrigin, TransactionValidationOutcome,
    TransactionValidator,
    error::{Eip8141PoolTransactionError, InvalidPoolTransactionError, PoolTransactionError},
    validate::{FrameValidationContext, ValidTransaction},
};

use crate::{BasePooledTx, ValidatorMetrics};

/// Base-specific transaction pool validation errors.
#[derive(Debug, thiserror::Error)]
pub enum BaseTxPoolError {
    /// The transaction's DA footprint exceeds the block gas limit.
    #[error(
        "transaction DA footprint ({transaction_da_footprint}) exceeds block gas limit ({block_gas_limit})"
    )]
    DaFootprintExceedsBlockGasLimit {
        /// The computed DA footprint of the transaction (`estimated_da_size` * `da_footprint_gas_scalar`).
        transaction_da_footprint: u64,
        /// The current block gas limit.
        block_gas_limit: u64,
    },
    /// The transaction carries validity predicates but is an EIP-7702
    /// transaction or comes from an EIP-7702 delegated sender.
    #[error("validity predicates are not allowed on EIP-7702 transactions or delegated senders")]
    DelegatedValidityTransaction,
}

impl PoolTransactionError for BaseTxPoolError {
    fn is_bad_transaction(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Cached Base-specific fee inputs pinned to an L2 head for EIP-8141 frame validation.
#[derive(Debug, Clone)]
pub struct CachedFrameFees {
    /// Block hash of the L2 head.
    pub hash: B256,
    /// Block number of the L2 head.
    pub number: u64,
    /// Reth frame validation context for this head.
    pub context: FrameValidationContext,
    /// L1 fee parameters extracted from the head's L1 attributes deposit.
    pub l1_block_info: L1BlockInfo,
    /// Whether the Base DA footprint feature is active at this head.
    pub da_footprint_active: bool,
    /// Active Base EVM spec ID at this head.
    pub spec_id: BaseSpecId,
}

/// Tracks additional infos for the current block.
#[derive(Debug, Default)]
pub struct BaseL1BlockInfo {
    /// The current L1 block info.
    l1_block_info: RwLock<L1BlockInfo>,
    /// Recent head fee inputs pinned to the same head as the native validation prefix.
    frame_fees: RwLock<VecDeque<CachedFrameFees>>,
    /// Current block timestamp.
    timestamp: AtomicU64,
}

impl BaseL1BlockInfo {
    /// Returns the most recent timestamp
    pub fn timestamp(&self) -> u64 {
        self.timestamp.load(Ordering::Relaxed)
    }
}

/// Validator for Base transactions.
#[derive(Debug, Clone)]
pub struct BaseTransactionValidator<Client, Tx, Evm> {
    /// The type that performs the actual validation.
    inner: Arc<EthTransactionValidator<Client, Tx, Evm>>,
    /// Additional block info required for validation.
    block_info: Arc<BaseL1BlockInfo>,
    /// If true, ensure that the transaction's sender has enough balance to cover the L1 gas fee
    /// derived from the tracked L1 block info that is extracted from the first transaction in the
    /// L2 block.
    require_l1_data_gas_fee: bool,
}

impl<Client, Tx, Evm> BaseTransactionValidator<Client, Tx, Evm> {
    /// Returns the configured chain spec
    pub fn chain_spec(&self) -> Arc<Client::ChainSpec>
    where
        Client: ChainSpecProvider,
    {
        self.inner.chain_spec()
    }

    /// Returns the configured client
    pub fn client(&self) -> &Client {
        self.inner.client()
    }

    /// Returns the current block timestamp.
    fn block_timestamp(&self) -> u64 {
        self.block_info.timestamp.load(Ordering::Relaxed)
    }

    /// Whether to ensure that the transaction's sender has enough balance to also cover the L1 gas
    /// fee.
    pub fn require_l1_data_gas_fee(self, require_l1_data_gas_fee: bool) -> Self {
        Self { require_l1_data_gas_fee, ..self }
    }

    /// Returns whether this validator also requires the transaction's sender to have enough balance
    /// to cover the L1 gas fee.
    pub const fn requires_l1_data_gas_fee(&self) -> bool {
        self.require_l1_data_gas_fee
    }
}

impl<Client, Tx, Evm> BaseTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: Upgrades>
        + StateProviderFactory
        + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>
        + Sync,
    Tx: EthPoolTransaction + BasePooledTx,
    Evm: ConfigureEvm,
{
    /// Create a new [`BaseTransactionValidator`].
    pub fn new(inner: EthTransactionValidator<Client, Tx, Evm>) -> Self {
        let this = Self::with_block_info(inner, BaseL1BlockInfo::default());
        if let Ok(Some(block)) =
            this.inner.client().block_by_number_or_tag(alloy_eips::BlockNumberOrTag::Latest)
        {
            // genesis block has no txs, so we can't extract L1 info, we set the block info to empty
            // so that we will accept txs into the pool before the first block
            if block.header().number() == 0 {
                let timestamp = block.header().timestamp();
                this.block_info.timestamp.store(timestamp, Ordering::Relaxed);
            } else {
                this.update_l1_block_info(block.header(), block.body().transactions());
            }
            this.update_frame_fees(block.header(), block.header().hash_slow());
        }

        this
    }

    /// Create a new [`BaseTransactionValidator`] with the given [`BaseL1BlockInfo`].
    pub fn with_block_info(
        inner: EthTransactionValidator<Client, Tx, Evm>,
        block_info: BaseL1BlockInfo,
    ) -> Self {
        Self {
            inner: Arc::new(inner),
            block_info: Arc::new(block_info),
            require_l1_data_gas_fee: true,
        }
    }

    /// Update the block clock and L1 block info from the given header and its
    /// transactions.
    ///
    /// The L1 block info is read from the first (system) transaction.
    ///
    /// Note: the system transactions are optional, in case this is used in a dev setup
    pub fn update_l1_block_info<H, T>(&self, header: &H, transactions: &[T])
    where
        H: BlockHeader,
        T: Transaction,
    {
        let timestamp = header.timestamp();
        self.block_info.timestamp.store(timestamp, Ordering::Relaxed);

        if let Some(Ok(l1_block_info)) =
            transactions.first().map(base_execution_evm::extract_l1_info_from_tx)
        {
            *self.block_info.l1_block_info.write() = l1_block_info;
        }
    }

    fn frame_context(&self, header: &HeaderTy<Evm::Primitives>) -> Option<FrameValidationContext> {
        if !self
            .chain_spec()
            .fork_condition(BaseUpgrade::Zenith)
            .active_at_timestamp(header.timestamp())
        {
            return None;
        }
        let env = self.inner.evm_config().evm_env(header).ok()?;
        Some(FrameValidationContext {
            version: *env.version(),
            base_fee: env.block_env().basefee,
            blob_fee: env.block_env().blob_basefee,
        })
    }

    fn record_frame_fees(
        &self,
        hash: B256,
        number: u64,
        context: FrameValidationContext,
        info: L1BlockInfo,
        da_footprint_active: bool,
        spec_id: BaseSpecId,
    ) {
        const MAX_CACHED_HEADS: usize = 8;
        let mut cache = self.block_info.frame_fees.write();
        if let Some(pos) = cache.iter().position(|entry| entry.hash == hash) {
            cache.remove(pos);
        }
        cache.push_front(CachedFrameFees {
            hash,
            number,
            context,
            l1_block_info: info,
            da_footprint_active,
            spec_id,
        });
        while cache.len() > MAX_CACHED_HEADS {
            cache.pop_back();
        }
    }

    fn update_frame_fees(&self, header: &HeaderTy<Evm::Primitives>, hash: B256) {
        if let Some(context) = self.frame_context(header) {
            let timestamp = header.timestamp();
            let da_footprint_active = self
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::DaFootprint, timestamp);
            let spec_id = BaseSpecId::from_timestamp(self.chain_spec().as_ref(), timestamp);
            let info = self.block_info.l1_block_info.read().clone();
            self.record_frame_fees(hash, header.number(), context, info, da_footprint_active, spec_id);
        }
    }

    fn frame_fees_at(&self, head: B256) -> Option<(L1BlockInfo, FrameValidationContext)> {
        if let Some(entry) =
            self.block_info.frame_fees.read().iter().find(|entry| entry.hash == head)
        {
            return Some((entry.l1_block_info.clone(), entry.context));
        }
        // Reth reads the latest header independently of pool head notifications.
        // Cache the resolved head in the bounded ring so concurrent validations at the same
        // tip avoid redundant block reads without disturbing the canonical tip entry.
        let block = self.client().block_by_hash(head).ok()??;
        let header = block.header();
        let context = self.frame_context(header)?;
        let info = if header.number() == 0 {
            L1BlockInfo::default()
        } else {
            base_execution_evm::extract_l1_info_from_tx(block.body().transactions().first()?)
                .ok()?
        };
        let timestamp = header.timestamp();
        let da_footprint_active = self
            .chain_spec()
            .is_feature_active_at_timestamp(BaseFeature::DaFootprint, timestamp);
        let spec_id = BaseSpecId::from_timestamp(self.chain_spec().as_ref(), timestamp);
        let mut cache = self.block_info.frame_fees.write();
        if !cache.iter().any(|entry| entry.hash == head) {
            const MAX_CACHED_HEADS: usize = 8;
            cache.push_back(CachedFrameFees {
                hash: head,
                number: header.number(),
                context,
                l1_block_info: info.clone(),
                da_footprint_active,
                spec_id,
            });
            while cache.len() > MAX_CACHED_HEADS {
                cache.pop_back();
            }
        }
        Some((info, context))
    }

    /// Validates a single transaction.
    ///
    /// See also [`TransactionValidator::validate_transaction`]
    ///
    /// This behaves the same as [`BaseTransactionValidator::validate_one_with_state`], but creates
    /// a new state provider internally.
    pub async fn validate_one(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        self.validate_one_with_state(origin, transaction, &mut None).await
    }

    /// Validates a single transaction with a provided state provider.
    ///
    /// This allows reusing the same state provider across multiple transaction validations.
    ///
    /// See also [`TransactionValidator::validate_transaction`]
    ///
    /// This behaves the same as [`EthTransactionValidator::validate_one_with_state`], but in
    /// addition applies Base-specific validity checks:
    /// - ensures tx is not eip4844
    /// - ensures that the account has enough balance to cover the L1 gas cost
    pub async fn validate_one_with_state(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &mut Option<Box<dyn AccountInfoReader + Send>>,
    ) -> TransactionValidationOutcome<Tx> {
        let start = Instant::now();
        let outcome = self.validate_one_with_state_inner(origin, transaction, state);
        ValidatorMetrics::validate_seconds().record(start.elapsed().as_secs_f64());
        outcome
    }

    fn validate_one_with_state_inner(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &mut Option<Box<dyn AccountInfoReader + Send>>,
    ) -> TransactionValidationOutcome<Tx> {
        // Only the protocol pool tracks frame reservations. Private admission bypasses
        // Reth's prefix simulation and validity transactions use a separate store.
        if transaction.is_eip4844()
            || (transaction.is_eip8141()
                && (!self
                    .chain_spec()
                    .fork_condition(BaseUpgrade::Zenith)
                    .active_at_timestamp(self.block_timestamp())
                    || transaction
                        .frame_transaction()
                        .is_none_or(|frame| !frame.blob_versioned_hashes.is_empty())
                    || origin.is_private()
                    || !transaction.validity_conditions().is_empty()))
        {
            return TransactionValidationOutcome::Invalid(
                transaction,
                InvalidTransactionError::TxTypeNotSupported.into(),
            );
        }

        let outcome = self.inner.validate_one_with_state(origin, transaction, state);
        if let TransactionValidationOutcome::Valid { transaction: valid, .. } = &outcome
            && valid.transaction().is_eip8141()
            && valid.transaction().frame_validation().is_none()
        {
            return TransactionValidationOutcome::Error(
                *valid.transaction().hash(),
                Box::new(Eip8141PoolTransactionError::PublicMempoolValidationUnavailable),
            );
        }
        self.apply_base_checks(Self::reject_delegated_validity(outcome))
    }

    /// Rejects a transaction with validity predicates that delegates an account
    /// via EIP-7702 or whose sender is EIP-7702 delegated.
    ///
    /// Validity transactions live in their own pool, which does not enforce
    /// reth's in-flight limits for delegated accounts and pending
    /// authorizations. Keeping delegation out of validity transactions entirely
    /// means those limits never need to span both pools. A sender delegated
    /// after admission loses its validity transactions on the code change (see
    /// `BaseTransactionPool::apply_state_diff`).
    fn reject_delegated_validity(
        outcome: TransactionValidationOutcome<Tx>,
    ) -> TransactionValidationOutcome<Tx> {
        match outcome {
            TransactionValidationOutcome::Valid {
                transaction, bytecode_hash, authorities, ..
            } if !transaction.transaction().validity_conditions().is_empty()
                && (authorities.is_some()
                    || bytecode_hash.is_some_and(|hash| hash != KECCAK_EMPTY)) =>
            {
                TransactionValidationOutcome::Invalid(
                    transaction.into_transaction(),
                    InvalidPoolTransactionError::other(
                        BaseTxPoolError::DelegatedValidityTransaction,
                    ),
                )
            }
            outcome => outcome,
        }
    }

    fn frame_budget_covers_fees(
        budget: U256,
        tip: U256,
        gas: U256,
        base_fee: U256,
        extras: U256,
    ) -> bool {
        gas.checked_mul(base_fee)
            .and_then(|base| budget.checked_sub(base))
            .is_some_and(|remaining| remaining.saturating_sub(gas.saturating_mul(tip)) >= extras)
    }

    /// Performs the necessary Base-specific checks on top of the regular eth outcome: the DA
    /// footprint limit and that `balance` covers the transaction's
    /// cost plus its L1 data and operator fees.
    fn apply_base_checks(
        &self,
        outcome: TransactionValidationOutcome<Tx>,
    ) -> TransactionValidationOutcome<Tx> {
        if !self.requires_l1_data_gas_fee() {
            // no need to check L1 gas fee
            return outcome;
        }
        // ensure that the account has enough balance to cover the L1 gas cost
        if let TransactionValidationOutcome::Valid {
            balance,
            state_nonce,
            transaction: mut valid_tx,
            propagate,
            bytecode_hash,
            authorities,
        } = outcome
        {
            let tx = valid_tx.transaction();
            let (mut l1_block_info, frame_context) = if let Some(metadata) = tx.frame_validation() {
                let Some((l1, context)) = self.frame_fees_at(metadata.head_hash) else {
                    return TransactionValidationOutcome::Error(
                        *tx.hash(),
                        Box::new(std::io::Error::other("frame validation fee inputs unavailable")),
                    );
                };
                (l1, Some(context))
            } else {
                (self.block_info.l1_block_info.read().clone(), None)
            };

            // Check to ensure tx doesn't exceed the DA footprint limit
            if self
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::DaFootprint, self.block_timestamp())
            {
                let da_footprint = valid_tx.transaction().estimated_da_size().saturating_mul(
                    l1_block_info
                        .da_footprint_gas_scalar
                        .unwrap_or(DaFootprintGasScalarUpdate::DEFAULT_DA_FOOTPRINT_GAS_SCALAR)
                        as u64,
                );
                let block_gas_limit = self.inner.block_gas_limit();
                if da_footprint > block_gas_limit {
                    return TransactionValidationOutcome::Invalid(
                        valid_tx.into_transaction(),
                        InvalidPoolTransactionError::other(
                            BaseTxPoolError::DaFootprintExceedsBlockGasLimit {
                                transaction_da_footprint: da_footprint,
                                block_gas_limit,
                            },
                        ),
                    );
                }
            }

            let encoded = valid_tx.transaction().encoded_2718();

            // Must mirror the execution-side cost in `BaseHandler` (L1 data fee + operator fee
            // post-Isthmus); otherwise operator-fee-underfunded txs get admitted but never execute.
            let spec_id = BaseSpecId::from_timestamp(self.chain_spec(), self.block_timestamp());
            if let (Some(frame), Some(context)) = (tx.frame_transaction(), frame_context) {
                // Reth reserves the entire signed budget against the approved payer.
                // Native escrow takes the requested tip up to that budget; Base fees
                // must fit in what remains, not be charged separately to the sender.
                let affordable =
                    FrameGas::calculate(frame, &context.version).ok().is_some_and(|limits| {
                        let gas = U256::from(limits.maximum);
                        let extras = l1_block_info.tx_cost(&encoded, gas, spec_id);
                        Self::frame_budget_covers_fees(
                            frame.fees.max_fee,
                            frame.fees.max_priority_fee_per_gas,
                            gas,
                            context.base_fee,
                            extras,
                        )
                    });
                drop(encoded);
                if !affordable {
                    return TransactionValidationOutcome::Invalid(
                        valid_tx.into_transaction(),
                        Eip8141PoolTransactionError::PublicMempoolPolicy(
                            "signed frame budget does not cover Base fees",
                        )
                        .into(),
                    );
                }
                return TransactionValidationOutcome::Valid {
                    balance,
                    state_nonce,
                    transaction: valid_tx,
                    propagate,
                    bytecode_hash,
                    authorities,
                };
            }
            let cost_addition = l1_block_info.tx_cost(
                &encoded,
                U256::from(valid_tx.transaction().gas_limit()),
                spec_id,
            );
            // Reserve the L1 data and operator fees in `cost()` so the pool's cumulative
            // per-sender balance check covers them too. This check only compares one transaction
            // with the on-chain balance; later nonces must also leave room for the fees of earlier
            // ones. Fees are priced at admission and not re-priced when L1 fee parameters change.
            match &mut valid_tx {
                ValidTransaction::Valid(tx)
                | ValidTransaction::ValidWithSidecar { transaction: tx, .. } => {
                    tx.set_l1_operator_fee_reservation(cost_addition)
                }
            }
            let cost = *valid_tx.transaction().cost();

            // Checks for max cost
            if cost > balance {
                return TransactionValidationOutcome::Invalid(
                    valid_tx.into_transaction(),
                    InvalidTransactionError::InsufficientFunds(
                        GotExpected { got: balance, expected: cost }.into(),
                    )
                    .into(),
                );
            }

            return TransactionValidationOutcome::Valid {
                balance,
                state_nonce,
                transaction: valid_tx,
                propagate,
                bytecode_hash,
                authorities,
            };
        }
        outcome
    }
}

impl<Client, Tx, Evm> TransactionValidator for BaseTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: Upgrades>
        + StateProviderFactory
        + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>
        + Sync,
    Tx: EthPoolTransaction + BasePooledTx,
    Evm: ConfigureEvm,
{
    type Transaction = Tx;
    type Block = BlockTy<Evm::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        self.validate_one(origin, transaction).await
    }

    /// Validates the batch in order against one state provider, as reth's
    /// `EthTransactionValidator` does, instead of opening one per transaction.
    async fn validate_transactions(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Self::Transaction), IntoIter: Send>
        + Send,
    ) -> Vec<TransactionValidationOutcome<Self::Transaction>> {
        let mut state = None;
        let mut outcomes = Vec::new();
        for (origin, transaction) in transactions {
            outcomes.push(self.validate_one_with_state(origin, transaction, &mut state).await);
        }
        outcomes
    }

    fn max_tx_input_bytes(&self) -> usize {
        self.inner.max_tx_input_bytes()
    }

    fn frame_validation_context(
        &self,
        new_tip_block: &SealedBlock<Self::Block>,
    ) -> Option<FrameValidationContext> {
        let header = new_tip_block.header();
        let new_context = self.frame_context(header)?;
        let new_l1 = if header.number() == 0 {
            L1BlockInfo::default()
        } else {
            base_execution_evm::extract_l1_info_from_tx(
                new_tip_block.body().transactions().first()?,
            )
            .ok()?
        };
        let timestamp = header.timestamp();
        let new_da =
            self.chain_spec().is_feature_active_at_timestamp(BaseFeature::DaFootprint, timestamp);
        let new_spec = BaseSpecId::from_timestamp(self.chain_spec().as_ref(), timestamp);
        let cache = self.block_info.frame_fees.read();
        let prev = cache.front()?;
        // Skip full revalidation only when Base-specific L1/operator fees, DA footprint gating,
        // and fork rules are identical to the previous tip; Reth still revalidates any frame
        // affected by state changes, timestamps, or base/blob fee movements.
        if new_l1 == prev.l1_block_info
            && new_da == prev.da_footprint_active
            && new_spec == prev.spec_id
            && new_context.version == prev.context.version
        {
            Some(new_context)
        } else {
            None
        }
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        self.inner.on_new_head_block(new_tip_block);
        self.update_l1_block_info(new_tip_block.header(), new_tip_block.body().transactions());
        self.update_frame_fees(new_tip_block.header(), new_tip_block.hash());
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::SignerRecoverable};
    use alloy_eips::{eip2718::Encodable2718, eip7825::MAX_TX_GAS_LIMIT_OSAKA};
    use alloy_primitives::{Address, TxKind, U256, bytes, hex::decode};
    use alloy_signer::SignerSync;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{BasePrimitives, BaseTransactionSigned, BaseTxEnvelope, TxDeposit};
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_test_utils::{
        Account, DEVNET_CHAIN_ID, build_test_genesis_azul, build_test_genesis_everest,
    };
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        TransactionOrigin, TransactionValidationOutcome, blobstore::InMemoryBlobStore,
        validate::EthTransactionValidatorBuilder,
    };

    use super::*;
    use crate::BasePooledTransaction;

    /// L1 attribute deposit calldata that activates Isthmus and seeds a non-zero
    /// `operator_fee_scalar`/`operator_fee_constant`. Mirrors the fixture used by
    /// `parse_l1_info_isthmus` in `crates/execution/evm/src/l1.rs`.
    const ISTHMUS_L1_INFO_DATA_HEX: &str = concat!(
        "098999be00000558000c5fc500000000000000030000000067a9f765",
        "0000000000000029000000000000000000000000000000000000000000000000",
        "00000000006a6d090000000000000000000000000000000000000000000000000000000000000001",
        "72fcc8e8886636bdbe96ba0e4baab67ea7e7811633f52b52e8cf7a5123213b6f",
        "000000000000000000000000d3f2c5afb2d76f5579f326b0cd7da5f5a4126c35",
        "00004e2000000000000001f4",
    );

    #[tokio::test]
    async fn everest_admission_prices_intrinsic_gas_and_caps_only_regular_gas_at_osaka_limit() {
        let signer = Account::Alice.signer();
        let sender = signer.address();
        let recipient = Address::repeat_byte(0xee);
        for (genesis, everest) in
            [(build_test_genesis_azul(), false), (build_test_genesis_everest(), true)]
        {
            let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
            let client = MockEthProvider::<BasePrimitives>::new()
                .with_chain_spec(Arc::clone(&chain_spec))
                .with_genesis_block();
            client.add_account(sender, ExtendedAccount::new(0, U256::from(10u64.pow(18))));
            let inner =
                EthTransactionValidatorBuilder::new(client, BaseEvmConfig::base(chain_spec))
                    .build(InMemoryBlobStore::default());
            let validator =
                BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                    .require_l1_data_gas_fee(false);
            for (to, value, gas_limit, accepted) in [
                (sender, 1u64, 12_000, everest),
                (recipient, 0, 14_999, false),
                (recipient, 0, 15_000, everest),
                (recipient, 1, 15_000, false),
                (recipient, 1, 21_000, true),
                (recipient, 0, MAX_TX_GAS_LIMIT_OSAKA + 1, everest),
            ] {
                let tx = TxEip1559 {
                    chain_id: DEVNET_CHAIN_ID,
                    gas_limit,
                    max_fee_per_gas: 1_000,
                    to: TxKind::Call(to),
                    value: U256::from(value),
                    ..Default::default()
                };
                let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
                let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
                let len = envelope.encode_2718_len();
                let pooled: BasePooledTransaction =
                    BasePooledTransaction::new(envelope.try_into_recovered().unwrap(), len);
                let outcome = validator.validate_one(TransactionOrigin::External, pooled).await;
                assert_eq!(
                    outcome.is_valid(),
                    accepted,
                    "everest={everest}, to={to}, value={value}, gas_limit={gas_limit}: {outcome:?}"
                );
            }
        }
    }

    /// Regression test for `HackerOne` #74725.
    ///
    /// Asserts that the txpool affordability check accounts for the post-Isthmus operator fee, so a
    /// sender funded only for `tx.cost + l1_data_fee` (but not the additional operator fee) is
    /// rejected at admission instead of being accepted and later failing during execution with
    /// `LackOfFundForMaxFee`.
    #[tokio::test]
    async fn rejects_tx_underfunded_for_operator_fee_post_isthmus() {
        let chain_config = ChainConfig::mainnet();
        let chain_spec = Arc::new(BaseChainSpec::mainnet());

        let signer = Account::Alice.signer();
        let sender = signer.address();
        let tx = TxEip1559 {
            chain_id: chain_config.chain_id,
            nonce: 0,
            gas_limit: 50_000,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(Address::random()),
            value: U256::ZERO,
            access_list: Default::default(),
            input: bytes!("FACADE"),
        };
        let gas_limit = tx.gas_limit;
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
        let recovered_tx = envelope.clone().try_into_recovered().unwrap();
        let encoded = recovered_tx.encoded_2718();

        let isthmus_data = decode(ISTHMUS_L1_INFO_DATA_HEX).expect("valid hex fixture");
        let mut l1_block_info = base_execution_evm::parse_l1_info(&isthmus_data).unwrap();
        let l1_only_cost = base_execution_evm::RethL1BlockInfo::l1_tx_data_fee(
            &mut l1_block_info,
            Arc::clone(&chain_spec),
            chain_config.isthmus_timestamp,
            &encoded,
            false,
        )
        .unwrap();
        let full_additional_cost = l1_block_info.tx_cost(
            &encoded,
            U256::from(gas_limit),
            BaseSpecId::from_timestamp(Arc::clone(&chain_spec), chain_config.isthmus_timestamp),
        );
        let execution_cost = U256::from(envelope.value()).saturating_add(U256::from(
            envelope.max_fee_per_gas().saturating_mul(envelope.gas_limit() as u128),
        ));
        let balance = execution_cost.saturating_add(l1_only_cost);

        assert!(
            full_additional_cost > l1_only_cost,
            "fixture must produce a non-zero operator fee post-Isthmus"
        );
        assert!(
            execution_cost.saturating_add(full_additional_cost) > balance,
            "balance must be insufficient once the operator fee is included"
        );

        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        client.add_account(sender, ExtendedAccount::new(0, balance));
        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let inner = EthTransactionValidatorBuilder::new(client, evm_config)
            .no_shanghai()
            .no_cancun()
            .build(InMemoryBlobStore::default());
        let validator =
            BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());

        let header = alloy_consensus::Header {
            timestamp: chain_config.isthmus_timestamp,
            ..Default::default()
        };
        let l1_info_tx: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 0,
            is_system_transaction: false,
            input: isthmus_data.into(),
        }
        .into();
        validator.update_l1_block_info(&header, &[l1_info_tx]);

        let pooled_tx: BasePooledTransaction =
            BasePooledTransaction::new(recovered_tx, envelope.encode_2718_len());
        let outcome = validator.validate_one(TransactionOrigin::External, pooled_tx).await;

        match outcome {
            TransactionValidationOutcome::Invalid(_, err) => {
                assert!(
                    matches!(
                        err,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::InsufficientFunds(_)
                        )
                    ),
                    "expected InsufficientFunds, got: {err:?}"
                );
            }
            other => panic!(
                "expected operator-fee-underfunded tx to be rejected at admission, got {other:?}"
            ),
        }
    }

    #[test]
    fn frame_validation_context_reuses_when_l1_fees_unchanged_and_revalidates_on_change() {
        let mut genesis = build_test_genesis_everest();
        genesis
            .config
            .extra_fields
            .insert_value(
                "base".to_string(),
                serde_json::json!({ "v1": 0, "everest": 0, "zenith": 0 }),
            )
            .unwrap();
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        let inner = EthTransactionValidatorBuilder::new(client, BaseEvmConfig::base(chain_spec))
            .build::<BasePooledTransaction, _>(InMemoryBlobStore::default());
        let validator =
            BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());

        let isthmus_a = decode(ISTHMUS_L1_INFO_DATA_HEX).expect("valid hex");
        let mut isthmus_b = isthmus_a.clone();
        // Mutate operator_fee_constant (last byte) to simulate an L1/operator fee change.
        *isthmus_b.last_mut().unwrap() ^= 0x01;

        let make_block = |number: u64, l1_data: Vec<u8>| {
            let header = alloy_consensus::Header {
                number,
                timestamp: 100 + number,
                base_fee_per_gas: Some(1_000_000),
                ..Default::default()
            };
            let l1_tx: BaseTransactionSigned = TxDeposit {
                source_hash: Default::default(),
                from: Address::ZERO,
                to: TxKind::Create,
                mint: 0,
                value: U256::ZERO,
                gas_limit: 0,
                is_system_transaction: false,
                input: l1_data.into(),
            }
            .into();
            SealedBlock::seal_slow(base_common_consensus::BaseBlock {
                header,
                body: alloy_consensus::BlockBody {
                    transactions: vec![l1_tx],
                    ..Default::default()
                },
            })
        };

        let blk1 = make_block(1, isthmus_a.clone());
        // Before any head has been observed, frame_validation_context falls back to full revalidation.
        assert!(validator.frame_validation_context(&blk1).is_none());
        validator.on_new_head_block(&blk1);

        // Same L1/operator fees on block 2: unaffected frames can reuse their cached proof.
        let blk2 = make_block(2, isthmus_a);
        assert!(validator.frame_validation_context(&blk2).is_some());
        validator.on_new_head_block(&blk2);

        // Changed L1/operator fees on block 3: force full revalidation.
        let blk3 = make_block(3, isthmus_b);
        assert!(validator.frame_validation_context(&blk3).is_none());

        // Head-transition race: pricing blk3 before on_new_head_block(&blk3) runs caches blk3
        // without displacing blk2 as the canonical front entry used by frame_validation_context.
        validator.client().add_block(blk3.hash(), blk3.clone().into_block());
        assert!(validator.frame_fees_at(blk3.hash()).is_some());
        assert!(validator.frame_validation_context(&blk3).is_none());
    }
}
