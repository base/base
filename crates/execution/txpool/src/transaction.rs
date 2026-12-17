use core::fmt::Debug;
use std::{
    borrow::Cow,
    sync::{Arc, OnceLock},
};

use alloy_consensus::{
    BlobTransactionValidationError, Transaction, TxEip8141, Typed2718, transaction::Recovered,
};
use alloy_eips::{
    eip2718::{Eip2718Result, Encodable2718, WithEncoded},
    eip2930::AccessList,
    eip7594::BlobTransactionSidecarVariant,
    eip7702::SignedAuthorization,
};
use alloy_primitives::{Address, B256, Bytes, Signature, TxHash, TxKind, U256, U512};
use base_bundles::MeterBundleResponse;
use base_common_consensus::BaseTransactionSigned;
use c_kzg::KzgSettings;
use reth_primitives_traits::{InMemorySize, SignedTransaction};
use reth_transaction_pool::{
    EthBlobTransactionSidecar, EthPoolTransaction, EthPooledTransaction, PoolTransaction,
    PriceBumpConfig, TxEip8141ValidationError, validate::FrameValidation,
};

use crate::estimated_da_size::DataAvailabilitySized;

/// Returns current time as milliseconds since Unix epoch.
pub fn unix_time_millis() -> u128 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(dur) => dur.as_millis(),
        Err(err) => {
            tracing::warn!(error = %err, "system clock before Unix epoch, using 0 as timestamp");
            0
        }
    }
}

/// Pool transaction for Base.
///
/// This type wraps the actual transaction and caches values that are frequently used by the pool.
/// For payload building this lazily tracks values that are required during payload building:
///  - Estimated compressed size of this transaction
#[derive(Debug, Clone, derive_more::Deref)]
pub struct BasePooledTransaction<
    Cons = BaseTransactionSigned,
    Pooled = base_common_consensus::BasePooledTransaction,
> {
    #[deref]
    inner: EthPooledTransaction<Cons>,
    /// Worst-case cost including the L1 data and operator fees reserved at validation; see
    /// [`BasePooledTx::set_l1_operator_fee_reservation`].
    cost: U256,
    /// The `FastLZ` compressed size of the EIP-2718 encoding, lazily computed.
    fastlz_size: OnceLock<u32>,
    /// The pooled transaction type.
    _pd: core::marker::PhantomData<Pooled>,
    /// Cached EIP-2718 encoded bytes of the transaction, lazily computed.
    encoded_2718: OnceLock<Bytes>,
    /// Timestamp (millis since Unix epoch) when this transaction was received.
    received_at: u128,
    /// Compiled conditions, shared across payload candidates; absent for ordinary transactions.
    validity_conditions: Option<Arc<crate::ValidityConditions>>,
    /// Sender authorization retained for builder forwarding.
    validity_signature: Option<Signature>,
    /// Whether a pool-full rejection of this transaction carries its diagnosed
    /// [`crate::ValidityPoolFullReason`]; set by raw validity ingress only.
    pool_full_diagnosis: bool,
    /// Optional `meter_bundle` result carried with the transaction.
    ///
    /// Behind [`Arc`] so [`Clone`] stays a pointer bump. Set from the wire `metering` field on
    /// builder inserts; `None` for locally validated transactions.
    metering: Option<Arc<MeterBundleResponse>>,
}

impl<Cons: SignedTransaction, Pooled> BasePooledTransaction<Cons, Pooled> {
    /// Create new instance of [Self].
    pub fn new(transaction: Recovered<Cons>, encoded_length: usize) -> Self {
        Self::new_with_received_at(transaction, encoded_length, unix_time_millis())
    }

    /// Create new instance with an explicit `received_at` timestamp (millis since Unix epoch).
    ///
    /// Primarily for testing.
    pub fn new_with_received_at(
        transaction: Recovered<Cons>,
        encoded_length: usize,
        received_at: u128,
    ) -> Self {
        let inner = EthPooledTransaction::new(transaction, encoded_length);
        Self {
            cost: inner.cost,
            inner,
            fastlz_size: Default::default(),
            _pd: core::marker::PhantomData,
            encoded_2718: Default::default(),
            received_at,
            validity_conditions: None,
            validity_signature: None,
            pool_full_diagnosis: false,
            metering: None,
        }
    }

    /// Attaches an in-process `meter_bundle` result to this transaction.
    #[must_use]
    pub fn with_metering(mut self, metering: MeterBundleResponse) -> Self {
        self.metering = Some(Arc::new(metering));
        self
    }

    /// Returns the attached `meter_bundle` result, if any.
    pub fn metering(&self) -> Option<&MeterBundleResponse> {
        self.metering.as_deref()
    }

    /// Sets the validity predicates required for this transaction's inclusion.
    ///
    /// Conditions are compiled once into timing bounds and separate state groups;
    /// each predicate is stored exactly once and re-combined for builder forwarding.
    #[must_use]
    pub fn with_validity_predicates(
        mut self,
        validity_predicates: Vec<crate::ValidityPredicate>,
    ) -> Self {
        self.validity_conditions = (!validity_predicates.is_empty())
            .then(|| Arc::new(crate::ValidityConditions::new(validity_predicates)));
        self.validity_signature = None;
        self
    }

    /// Returns every submitted predicate, regrouped by kind, for builder forwarding.
    /// Pool and builder checks must use [`Self::validity_conditions`] instead.
    pub fn validity_predicates(&self) -> impl Iterator<Item = &crate::ValidityPredicate> {
        self.validity_conditions().submitted()
    }

    /// Returns compiled validity conditions for pool and builder checks.
    #[must_use]
    pub fn validity_conditions(&self) -> &crate::ValidityConditions {
        self.validity_conditions.as_deref().unwrap_or_else(|| crate::ValidityConditions::empty())
    }

    /// Attaches a validity sidecar without verifying its signature.
    /// Raw ingress must validate authorization first; builder insertion trusts its forwarder.
    #[must_use]
    pub fn with_validity(mut self, validity: crate::TransactionValidity) -> Self {
        self = self.with_validity_predicates(validity.validity);
        self.validity_signature = validity.validity_signature;
        self
    }

    /// Asks the pool to explain a pool-full rejection of this transaction with a
    /// [`crate::ValidityPoolFullReason`] instead of the bare capacity error.
    ///
    /// The diagnosis runs after the node's admission lock is released, under the validity pool's
    /// read lock, so it blocks writers of the validity pool but not readers or other admissions.
    /// Only raw validity ingress on nodes that enable it opts in, because it reports the reason to
    /// the submitter. Builder inserts do not.
    ///
    /// The reason arrives as a [`reth_transaction_pool::error::PoolErrorKind::Other`], which
    /// reth's RPC error conversion reports as an internal error. A caller that opts in must
    /// recover it with [`crate::ValidityPoolFullReason::from_pool_error`] first.
    #[must_use]
    pub const fn with_pool_full_diagnosis(mut self) -> Self {
        self.pool_full_diagnosis = true;
        self
    }

    /// Returns the sender's validity-sidecar signature, if any.
    pub const fn validity_signature(&self) -> Option<Signature> {
        self.validity_signature
    }

    /// Returns the estimated compressed size of a transaction in bytes.
    /// This value is computed based on the following formula:
    /// `max(minTransactionSize, intercept + fastlzCoef*fastlzSize) / 1e6`
    /// Uses cached EIP-2718 encoded bytes to avoid recomputing the encoding for each estimation.
    pub fn estimated_compressed_size(&self) -> u64 {
        base_common_flz::tx_estimated_size_fjord_from_fastlz_size(self.fastlz_size()) / 1_000_000
    }

    /// Returns the `FastLZ` compressed size of the EIP-2718 encoding, computed once.
    pub fn fastlz_size(&self) -> u32 {
        *self.fastlz_size.get_or_init(|| base_common_flz::flz_compress_len(self.encoded_2718()))
    }

    /// Returns lazily computed EIP-2718 encoded bytes of the transaction.
    pub fn encoded_2718(&self) -> &Bytes {
        self.encoded_2718.get_or_init(|| self.inner.transaction().encoded_2718().into())
    }

    /// Decodes an EIP-2718 transaction whose sender is already known, keeping `encoded` as its
    /// cached [`Self::encoded_2718`] instead of re-encoding the decoded transaction on first use.
    ///
    /// The bytes are kept only when decoding consumed all of them and they are as long as the
    /// transaction's canonical encoding. Consuming every byte is not a proof on its own: as
    /// [`base_common_consensus::decode_2718_canonical`] notes, EIP-2718 decoders may accept a
    /// legacy transaction with a `0x00` type byte or a typed body without its type byte. Strict
    /// RLP decoding fixes every body byte, so such envelope variants are the remaining
    /// non-canonical forms, and each differs from the canonical length. The length check costs
    /// no encoding.
    ///
    /// Other input decodes, or fails to, exactly as before. When it decodes, the cache is filled
    /// from the decoded transaction, so the L1 fee and DA size always use the canonical encoding
    /// that sealed blocks carry.
    pub fn decode_2718_with_sender(encoded: Bytes, sender: Address) -> Eip2718Result<Self> {
        let mut buf = encoded.as_ref();
        let transaction = Cons::decode_2718(&mut buf)?;
        let canonical = buf.is_empty() && transaction.encode_2718_len() == encoded.len();
        let mut pooled = Self::new(Recovered::new_unchecked(transaction, sender), encoded.len());
        if canonical {
            debug_assert_eq!(
                pooled.inner.transaction().encoded_2718(),
                encoded.as_ref(),
                "exactly decoded bytes must be the canonical EIP-2718 encoding"
            );
            pooled.encoded_2718 = OnceLock::from(encoded);
        }
        Ok(pooled)
    }
}

impl<Cons: SignedTransaction, Pooled> DataAvailabilitySized
    for BasePooledTransaction<Cons, Pooled>
{
    fn estimated_da_size(&self) -> u64 {
        self.estimated_compressed_size()
    }
}

impl<Pooled> PoolTransaction for BasePooledTransaction<BaseTransactionSigned, Pooled>
where
    BaseTransactionSigned: From<Pooled>,
    Pooled: SignedTransaction + TryFrom<BaseTransactionSigned, Error: core::error::Error>,
{
    type TryFromConsensusError = <Pooled as TryFrom<BaseTransactionSigned>>::Error;
    type Consensus = BaseTransactionSigned;
    type Pooled = Pooled;

    fn pooled_into_consensus(tx: Self::Pooled) -> Self::Consensus {
        tx.into()
    }

    fn frame_validation(&self) -> Option<&Arc<FrameValidation>> {
        self.inner.frame_validation.as_ref()
    }

    fn set_frame_validation(&mut self, metadata: Arc<FrameValidation>) -> Result<(), &'static str> {
        let frame = self.frame_transaction().ok_or("not a frame transaction")?;
        if metadata.sender != self.sender()
            || metadata.sender != frame.sender
            || metadata.sender_nonce != frame.nonce
            || metadata.max_cost != frame.fees.max_fee
        {
            return Err("frame validation metadata does not match the signed transaction");
        }
        self.cost = metadata.max_cost;
        self.inner.frame_validation = Some(metadata);
        Ok(())
    }

    fn is_replacement_underpriced(
        &self,
        replacement: &Self,
        price_bumps: &PriceBumpConfig,
    ) -> bool {
        if self.is_eip8141() || replacement.is_eip8141() {
            // Reth's frame comparator is private. Compare both the full budget and tip
            // without narrowing, including replacements across transaction types.
            let budget = |tx: &Self| {
                tx.frame_transaction()
                    .map_or_else(|| tx.cost.saturating_sub(tx.value()), |frame| frame.fees.max_fee)
            };
            let underpriced = |old: U256, new: U256| {
                U512::from(new) * U512::from(100)
                    < U512::from(old)
                        * (U512::from(100) + U512::from(price_bumps.default_price_bump))
            };
            return underpriced(budget(self), budget(replacement))
                || underpriced(
                    self.priority_fee_or_price_u256(),
                    replacement.priority_fee_or_price_u256(),
                );
        }
        if !self.validity_conditions().is_empty() && !replacement.validity_conditions().is_empty() {
            return replacement.max_fee_per_gas() <= self.max_fee_per_gas();
        }
        price_bumps.is_replacement_underpriced(self, replacement)
    }

    fn clone_into_consensus(&self) -> Recovered<Self::Consensus> {
        self.inner.transaction().clone()
    }

    fn consensus_ref(&self) -> Recovered<&Self::Consensus> {
        self.inner.transaction().as_recovered_ref()
    }

    fn into_consensus(self) -> Recovered<Self::Consensus> {
        self.inner.transaction
    }

    fn into_consensus_with2718(self) -> WithEncoded<Recovered<Self::Consensus>> {
        let encoding = self.encoded_2718().clone();
        self.inner.transaction.into_encoded_with(encoding)
    }

    fn from_pooled(tx: Recovered<Self::Pooled>) -> Self {
        let encoded_len = tx.encode_2718_len();
        Self::new(tx.convert(), encoded_len)
    }

    fn hash(&self) -> &TxHash {
        alloy_consensus::transaction::TxHashRef::tx_hash(self.inner.transaction.inner())
    }

    fn sender(&self) -> Address {
        self.inner.transaction.signer()
    }

    fn sender_ref(&self) -> &Address {
        self.inner.transaction.signer_ref()
    }

    fn cost(&self) -> &U256 {
        &self.cost
    }

    fn encoded_length(&self) -> usize {
        self.inner.encoded_length
    }
}

impl<Cons: Typed2718, Pooled> Typed2718 for BasePooledTransaction<Cons, Pooled> {
    fn ty(&self) -> u8 {
        self.inner.ty()
    }
}

impl<Cons: InMemorySize, Pooled> InMemorySize for BasePooledTransaction<Cons, Pooled> {
    fn size(&self) -> usize {
        // Counted at its full length even before it is filled: subpools subtract
        // a transaction's size on removal exactly as they added it, so the size
        // must not change while the transaction is pooled.
        let encoding_size = core::mem::size_of::<OnceLock<Bytes>>() + self.inner.encoded_length;
        let validity_predicates_size = self.validity_conditions.as_ref().map_or(0, |conditions| {
            core::mem::size_of::<crate::ValidityConditions>() + conditions.heap_size()
        });
        let metering_size = self.metering.as_ref().map_or(0, |metering| {
            core::mem::size_of::<MeterBundleResponse>() + metering.heap_size()
        });
        self.inner.size()
            + core::mem::size_of::<u128>()
            + core::mem::size_of::<Option<Arc<crate::ValidityConditions>>>()
            + encoding_size
            + validity_predicates_size
            + core::mem::size_of::<Option<Arc<MeterBundleResponse>>>()
            + metering_size
    }
}

impl<Cons, Pooled> alloy_consensus::Transaction for BasePooledTransaction<Cons, Pooled>
where
    Cons: alloy_consensus::Transaction,
    Pooled: Debug + Send + Sync + 'static,
{
    fn frame_transaction(&self) -> Option<&TxEip8141> {
        self.inner.frame_transaction()
    }

    fn max_fee_per_gas_u256(&self) -> U256 {
        self.inner.max_fee_per_gas_u256()
    }

    fn max_priority_fee_per_gas_u256(&self) -> Option<U256> {
        self.inner.max_priority_fee_per_gas_u256()
    }

    fn priority_fee_or_price_u256(&self) -> U256 {
        self.inner.priority_fee_or_price_u256()
    }

    fn chain_id(&self) -> Option<u64> {
        self.inner.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.inner.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.inner.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.inner.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.inner.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.inner.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.inner.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.inner.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.inner.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.inner.kind()
    }

    fn is_create(&self) -> bool {
        self.inner.is_create()
    }

    fn value(&self) -> U256 {
        self.inner.value()
    }

    fn input(&self) -> &Bytes {
        self.inner.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.inner.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.inner.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.inner.authorization_list()
    }
}

impl<Pooled> EthPoolTransaction for BasePooledTransaction<BaseTransactionSigned, Pooled>
where
    BaseTransactionSigned: From<Pooled>,
    Pooled: SignedTransaction + TryFrom<BaseTransactionSigned>,
    <Pooled as TryFrom<BaseTransactionSigned>>::Error: core::error::Error,
{
    fn validate_eip8141_structure(&self) -> Result<(), TxEip8141ValidationError> {
        if let Some(frame) = self.frame_transaction() {
            frame.validate()?;
        }
        Ok(())
    }

    fn take_blob(&mut self) -> EthBlobTransactionSidecar {
        EthBlobTransactionSidecar::None
    }

    fn try_into_pooled_eip4844(
        self,
        _sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        None
    }

    fn try_from_eip4844(
        _tx: Recovered<Self::Consensus>,
        _sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        None
    }

    fn validate_blob(
        &self,
        _sidecar: &BlobTransactionSidecarVariant,
        _settings: &KzgSettings,
    ) -> Result<(), BlobTransactionValidationError> {
        Err(BlobTransactionValidationError::NotBlobTransaction(self.ty()))
    }
}

/// Helper trait to provide payload builder with access to encoded bytes of
/// transaction.
pub trait BasePooledTx: PoolTransaction + DataAvailabilitySized {
    /// Returns the EIP-2718 encoded bytes of the transaction.
    fn encoded_2718(&self) -> Cow<'_, Bytes>;

    /// Returns the `FastLZ` compressed size of [`Self::encoded_2718`].
    fn fastlz_size(&self) -> u32;

    /// Adds the L1 data and operator fees the sender must also cover to
    /// [`PoolTransaction::cost`], replacing any previous reservation.
    ///
    /// The pool sums `cost()` over a sender's consecutive nonces to decide which are executable.
    /// Without the reservation, it marks later transactions pending even when execution would
    /// reject them for insufficient funds.
    fn set_l1_operator_fee_reservation(&mut self, fee: U256);

    /// Returns the compiled conditions used for pool and builder enforcement.
    ///
    /// Implementations must supply their ingested metadata, or explicitly return
    /// [`crate::ValidityConditions::empty`] when they never carry validity predicates.
    /// This required source prevents legacy implementations from silently forwarding
    /// predicates that are not enforced.
    fn validity_conditions(&self) -> &crate::ValidityConditions;

    /// Returns whether a pool-full rejection of this transaction must carry its diagnosed
    /// [`crate::ValidityPoolFullReason`]. Defaults to `false`.
    fn pool_full_diagnosis(&self) -> bool {
        false
    }

    /// Returns the attached `meter_bundle` result, if any.
    fn metering(&self) -> Option<&MeterBundleResponse> {
        None
    }
}

impl<Pooled> BasePooledTx for BasePooledTransaction<BaseTransactionSigned, Pooled>
where
    BaseTransactionSigned: From<Pooled>,
    Pooled: SignedTransaction + TryFrom<BaseTransactionSigned>,
    <Pooled as TryFrom<BaseTransactionSigned>>::Error: core::error::Error,
{
    fn encoded_2718(&self) -> Cow<'_, Bytes> {
        Cow::Borrowed(self.encoded_2718())
    }

    fn fastlz_size(&self) -> u32 {
        self.fastlz_size()
    }

    fn set_l1_operator_fee_reservation(&mut self, fee: U256) {
        self.cost = self.inner.cost.saturating_add(fee);
    }

    fn validity_conditions(&self) -> &crate::ValidityConditions {
        self.validity_conditions.as_deref().unwrap_or_else(|| crate::ValidityConditions::empty())
    }

    fn pool_full_diagnosis(&self) -> bool {
        self.pool_full_diagnosis
    }

    fn metering(&self) -> Option<&MeterBundleResponse> {
        self.metering.as_deref()
    }
}

/// Trait for transactions that expose their received-at timestamp.
pub trait TimestampedTransaction {
    /// Returns the time (millis since Unix epoch) when this transaction was received.
    fn received_at(&self) -> u128;
}

impl<Cons, Pooled> TimestampedTransaction for BasePooledTransaction<Cons, Pooled>
where
    Cons: SignedTransaction,
    Pooled: Send + Sync + 'static,
{
    fn received_at(&self) -> u128 {
        self.received_at
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::{
        SignableTransaction, Transaction, TxEip1559, TxEip8141, TxLegacy, transaction::Recovered,
    };
    use alloy_eips::{
        eip2718::Encodable2718,
        eip8141::{Frame, FrameLimits, FrameMode, TransactionFees},
    };
    use alloy_primitives::{Address, B256, Bytes, Sealable, Signature, TxKind, U256, bytes};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_bundles::{MeterBundleResponse, OpcodeGas, TransactionResult};
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, BasePrimitives, BaseTransactionSigned,
        TxDeposit,
    };
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_test_utils::{DEVNET_CHAIN_ID, build_test_genesis_everest};
    use reth_primitives_traits::InMemorySize;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        PoolTransaction, PriceBumpConfig, TransactionOrigin, TransactionValidationOutcome,
        blobstore::InMemoryBlobStore, validate::EthTransactionValidatorBuilder,
    };

    use crate::{
        BasePooledTransaction, BasePooledTx, BaseTransactionValidator, ValidityOperator,
        ValidityPredicate,
    };

    fn meter_response(results: usize) -> MeterBundleResponse {
        MeterBundleResponse {
            results: (0..results)
                .map(|_| TransactionResult {
                    coinbase_diff: U256::ZERO,
                    eth_sent_to_coinbase: U256::ZERO,
                    from_address: Address::ZERO,
                    gas_fees: U256::ZERO,
                    gas_price: U256::ZERO,
                    gas_used: 21_000,
                    to_address: None,
                    tx_hash: Default::default(),
                    value: U256::ZERO,
                    execution_time_us: 1,
                    opcode_gas: Vec::new(),
                })
                .collect(),
            total_gas_used: 21_000 * results as u64,
            ..MeterBundleResponse::default()
        }
    }

    fn signer() -> PrivateKeySigner {
        PrivateKeySigner::random()
    }

    fn eip1559_pooled_with_fees(
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        eip1559_with_input(max_priority_fee_per_gas, max_fee_per_gas, Bytes::new())
    }

    fn eip1559_with_input(
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
        input: Bytes,
    ) -> BasePooledTransaction {
        let signer = signer();
        let tx = TxEip1559 {
            chain_id: ChainConfig::mainnet().chain_id,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit: 21_000,
            input,
            to: TxKind::Call(Address::ZERO),
            ..Default::default()
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let pooled = ConsensusPooledTransaction::Eip1559(tx.into_signed(signature));
        BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
    }

    fn pooled_frame(budget: U256, tip: U256, blobs: Vec<B256>) -> BasePooledTransaction {
        let sender = Address::repeat_byte(0x41);
        let tx = TxEip8141 {
            chain_id: DEVNET_CHAIN_ID,
            sender,
            nonce_keys: Some(vec![]),
            frames: vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 50_000, state: 0 },
                ..Default::default()
            }],
            fees: TransactionFees { max_fee: budget, max_priority_fee_per_gas: tip },
            blob_versioned_hashes: blobs,
            ..Default::default()
        };
        let envelope = BaseTransactionSigned::Eip8141(tx.seal_slow());
        let len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), len)
    }

    #[test]
    fn frame_replacement_bumps_signed_budget_and_full_width_tip() {
        let unit = U256::from(u128::MAX);
        let frame = |budget: u64, tip: u64| {
            pooled_frame(unit * U256::from(budget), unit * U256::from(tip), vec![])
        };
        let original = frame(100, 10);
        let bumps = PriceBumpConfig::default();
        assert_eq!(original.max_priority_fee_per_gas_u256(), Some(unit * U256::from(10)));
        assert!(original.is_replacement_underpriced(&frame(109, 11), &bumps));
        assert!(original.is_replacement_underpriced(&frame(110, 10), &bumps));
        assert!(!original.is_replacement_underpriced(&frame(110, 11), &bumps));
    }

    #[tokio::test]
    async fn public_frame_admission_requires_zenith_and_reserves_signed_budget() {
        let budget = U256::from(1_000_000_000_000_000_000u64);
        for active in [false, true] {
            let mut genesis = build_test_genesis_everest();
            if active {
                genesis.config.extra_fields.get_mut("base").unwrap()["zenith"] =
                    serde_json::json!(0);
            }
            let spec = Arc::new(BaseChainSpec::from_genesis(genesis));
            let provider = MockEthProvider::<BasePrimitives>::new()
                .with_chain_spec(Arc::clone(&spec))
                .with_genesis_block();
            let tx = pooled_frame(budget, U256::ZERO, vec![]);
            // Native VERIFY code approves both execution and payment.
            provider.add_account(
                tx.sender(),
                ExtendedAccount::new(0, budget).with_bytecode(bytes!("60035f5faa00")),
            );
            let inner = EthTransactionValidatorBuilder::new(provider, BaseEvmConfig::base(spec))
                .no_eip4844()
                .build(InMemoryBlobStore::default())
                .with_frame_validation();
            // Simulate admission before the pool receives the canonical head notification.
            let validator = BaseTransactionValidator::with_block_info(inner, Default::default());
            let blob = pooled_frame(budget, U256::ZERO, vec![B256::repeat_byte(1)]);
            assert!(matches!(
                validator.validate_one(TransactionOrigin::External, blob).await,
                TransactionValidationOutcome::Invalid(..)
            ));
            let outcome = validator.validate_one(TransactionOrigin::External, tx).await;
            if !active {
                assert!(matches!(outcome, TransactionValidationOutcome::Invalid(..)));
                continue;
            }
            let TransactionValidationOutcome::Valid { transaction, .. } = outcome else {
                panic!("native frame simulation failed: {outcome:?}");
            };
            let admitted = transaction.transaction();
            let metadata = admitted.frame_validation().unwrap();
            assert_eq!(metadata.payer, admitted.sender());
            assert_eq!(metadata.max_cost, budget);
            assert_eq!(*admitted.cost(), budget);
        }
    }

    #[tokio::test]
    async fn rejects_deposit_transaction() {
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        let evm_config = BaseEvmConfig::base(chain_spec);
        let validator = EthTransactionValidatorBuilder::new(client, evm_config)
            .no_shanghai()
            .no_cancun()
            .build(InMemoryBlobStore::default());
        let validator = BaseTransactionValidator::new(validator);

        let origin = TransactionOrigin::External;
        let signer = Default::default();
        let deposit_tx = TxDeposit {
            source_hash: Default::default(),
            from: signer,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 0,
            is_system_transaction: false,
            input: Default::default(),
        };
        let signed_tx: BaseTransactionSigned = deposit_tx.into();
        let signed_recovered = Recovered::new_unchecked(signed_tx, signer);
        let len = signed_recovered.encode_2718_len();
        let pooled_tx: BasePooledTransaction = BasePooledTransaction::new(signed_recovered, len);
        let outcome = validator.validate_one(origin, pooled_tx).await;

        let err = match outcome {
            TransactionValidationOutcome::Invalid(_, err) => err,
            _ => panic!("Expected invalid transaction"),
        };
        assert_eq!(err.to_string(), "transaction type not supported");
    }

    fn balance_predicate() -> ValidityPredicate {
        ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        }
    }

    #[test]
    fn validity_replacement_only_requires_a_higher_max_fee() {
        let existing =
            eip1559_pooled_with_fees(10, 100).with_validity_predicates(vec![balance_predicate()]);
        let replacement =
            eip1559_pooled_with_fees(0, 101).with_validity_predicates(vec![balance_predicate()]);

        assert!(!existing.is_replacement_underpriced(&replacement, &PriceBumpConfig::default()));

        let unchanged_max_fee =
            eip1559_pooled_with_fees(100, 100).with_validity_predicates(vec![balance_predicate()]);
        assert!(
            existing.is_replacement_underpriced(&unchanged_max_fee, &PriceBumpConfig::default())
        );
    }

    #[test]
    fn validity_replacement_of_non_validity_transaction_uses_configured_price_bumps() {
        let existing = eip1559_pooled_with_fees(10, 100);
        for (tip, cap) in [(11, 109), (0, 110), (10, 110)] {
            let underpriced = eip1559_pooled_with_fees(tip, cap)
                .with_validity_predicates(vec![balance_predicate()]);
            assert!(existing.is_replacement_underpriced(&underpriced, &PriceBumpConfig::default()));
        }
        let replacement =
            eip1559_pooled_with_fees(11, 110).with_validity_predicates(vec![balance_predicate()]);
        assert!(!existing.is_replacement_underpriced(&replacement, &PriceBumpConfig::default()));
    }

    /// The DA size used for admission and packing is the Fjord estimate of the full encoding,
    /// floored at the minimum transaction size.
    #[test]
    fn estimated_compressed_size_matches_the_fjord_estimate_of_the_encoding() {
        let small = eip1559_pooled_with_fees(1, 2);
        // Pseudo-random bytes, so `FastLZ` cannot shrink them below the minimum.
        let metadata =
            (0u32..2_048).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect::<Vec<_>>();
        let large = eip1559_with_input(1, 2, Bytes::from(metadata));

        assert_eq!(small.estimated_compressed_size(), 100, "below the minimum size");
        for tx in [&small, &large] {
            assert_eq!(
                tx.estimated_compressed_size(),
                base_common_flz::tx_estimated_size_fjord_bytes(tx.encoded_2718())
            );
        }
        assert!(large.estimated_compressed_size() > 1_000);
    }

    #[test]
    fn in_memory_size_includes_the_cached_encoding() {
        const INPUT_LEN: usize = 1_024;
        let small = eip1559_pooled_with_fees(1, 2);
        let large = eip1559_with_input(1, 2, Bytes::from(vec![0xAB; INPUT_LEN]));

        assert!(
            large.size() >= small.size() + 2 * INPUT_LEN,
            "input is held decoded and again in the cached encoding"
        );
    }

    #[test]
    fn in_memory_size_is_unchanged_when_the_encoding_is_cached() {
        let transaction = eip1559_pooled_with_fees(1, 2);
        let size = transaction.size();

        assert!(!transaction.encoded_2718().is_empty());

        assert_eq!(transaction.size(), size, "pooled size must not change while pooled");
    }

    fn eip1559_encoded() -> (Bytes, Address) {
        let signer = signer();
        let tx = TxEip1559 {
            chain_id: ChainConfig::mainnet().chain_id,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            input: Bytes::from(vec![0xAB; 64]),
            ..Default::default()
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let signed: BaseTransactionSigned = tx.into_signed(signature).into();
        (signed.encoded_2718().into(), signer.address())
    }

    #[test]
    fn decode_2718_with_sender_reuses_the_received_encoding() {
        let (encoded, sender) = eip1559_encoded();

        let pooled =
            <BasePooledTransaction>::decode_2718_with_sender(encoded.clone(), sender).unwrap();

        assert_eq!(pooled.sender(), sender);
        assert_eq!(pooled.encoded_length(), encoded.len());
        assert_eq!(pooled.encoded_2718(), &encoded);
        assert_eq!(
            pooled.encoded_2718().as_ptr(),
            encoded.as_ptr(),
            "the cache shares the received bytes instead of re-encoding them"
        );
    }

    #[test]
    fn decode_2718_with_sender_excludes_trailing_bytes_from_the_encoding() {
        let (encoded, sender) = eip1559_encoded();
        let mut with_trailing = encoded.to_vec();
        with_trailing.extend_from_slice(&[0xFF; 8]);

        let pooled =
            <BasePooledTransaction>::decode_2718_with_sender(with_trailing.into(), sender).unwrap();

        assert_eq!(pooled.encoded_2718(), &encoded, "L1 fee and DA size use the canonical bytes");
    }

    /// Caching a non-canonical envelope would charge the L1 fee on bytes that sealed blocks do
    /// not carry. Each such input must be rejected or cached as its canonical encoding.
    #[test]
    fn decode_2718_with_sender_never_caches_non_canonical_envelopes() {
        let legacy: BaseTransactionSigned = TxLegacy {
            chain_id: Some(ChainConfig::mainnet().chain_id),
            nonce: 1,
            gas_price: 2,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            ..Default::default()
        }
        .into_signed(Signature::test_signature())
        .into();
        let legacy = Bytes::from(legacy.encoded_2718());
        let (typed, sender) = eip1559_encoded();
        let tagged_legacy = Bytes::from([&[0x00][..], legacy.as_ref()].concat());
        let untyped_body = typed.slice(1..);

        for (case, input, canonical) in [
            ("0x00-tagged legacy", tagged_legacy, legacy),
            ("typed body without type byte", untyped_body, typed),
        ] {
            if let Ok(pooled) = <BasePooledTransaction>::decode_2718_with_sender(input, sender) {
                assert_eq!(pooled.encoded_2718(), &canonical, "{case}");
            }
        }
    }

    #[test]
    fn decode_2718_with_sender_rejects_malformed_bytes() {
        let (encoded, sender) = eip1559_encoded();

        let truncated = encoded.slice(..encoded.len() - 1);

        assert!(<BasePooledTransaction>::decode_2718_with_sender(truncated, sender).is_err());
    }

    #[test]
    fn l1_operator_fee_reservation_replaces_previous_reservation() {
        let mut transaction = eip1559_pooled_with_fees(0, 1_000);
        let l2_cost = U256::from(21_000u64 * 1_000);
        assert_eq!(*transaction.cost(), l2_cost);

        transaction.set_l1_operator_fee_reservation(U256::from(5));
        assert_eq!(*transaction.cost(), l2_cost + U256::from(5));

        transaction.set_l1_operator_fee_reservation(U256::from(7));
        assert_eq!(*transaction.cost(), l2_cost + U256::from(7));
    }

    #[test]
    fn metering_defaults_to_none() {
        let transaction = eip1559_pooled_with_fees(1, 2);

        assert!(transaction.metering().is_none());
    }

    #[test]
    fn retains_metering() {
        let metering = meter_response(1);
        let transaction = eip1559_pooled_with_fees(1, 2).with_metering(metering.clone());

        assert_eq!(transaction.metering(), Some(&metering));
    }

    #[test]
    fn clone_shares_metering_arc() {
        let transaction = eip1559_pooled_with_fees(1, 2).with_metering(meter_response(1));
        let cloned = transaction.clone();

        assert!(
            core::ptr::eq(
                transaction.metering().expect("original should retain metering"),
                cloned.metering().expect("clone should retain metering"),
            ),
            "payload-building clones should share the metering Arc, not deep-copy it"
        );
    }

    #[test]
    fn in_memory_size_includes_metering_results() {
        let transaction = eip1559_pooled_with_fees(1, 2);
        let size_without_metering = transaction.size();
        let metering = meter_response(2);
        let results_size = core::mem::size_of_val(metering.results.as_slice());

        let transaction = transaction.with_metering(metering);

        assert_eq!(
            transaction.size(),
            size_without_metering + core::mem::size_of::<MeterBundleResponse>() + results_size,
            "attaching metering should add the Arc-allocated response plus the results slice"
        );
        assert!(transaction.metering().is_some(), "metering should stay attached");
    }

    #[test]
    fn in_memory_size_includes_opcode_gas_heap() {
        let transaction = eip1559_pooled_with_fees(1, 2);
        let size_without_metering = transaction.size();
        let opcode = OpcodeGas {
            contract_address: Address::ZERO,
            opcode: "SSTORE".to_string(),
            count: 1,
            gas_used: 20_000,
        };
        let mut metering = meter_response(1);
        metering.results[0].opcode_gas = vec![opcode];
        let results_size = core::mem::size_of_val(metering.results.as_slice());
        let opcode_gas_size = core::mem::size_of_val(metering.results[0].opcode_gas.as_slice());
        let opcode_name_size = "SSTORE".len();

        let transaction = transaction.with_metering(metering);

        assert_eq!(
            transaction.size(),
            size_without_metering
                + core::mem::size_of::<MeterBundleResponse>()
                + results_size
                + opcode_gas_size
                + opcode_name_size,
            "pool size should include Arc-allocated response, opcode_gas entries, and opcode name bytes"
        );
    }

    #[test]
    fn validity_clones_share_partitioned_batch_count_and_allocated_size() {
        let transaction = eip1559_pooled_with_fees(1, 2);
        let bare_size = transaction.size();
        let balance = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let block = ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThan,
            value: U256::from(9),
        };
        let mut submitted = Vec::with_capacity(17);
        submitted.extend([balance.clone(), block.clone(), block.clone(), balance.clone()]);
        // Forwarding yields timing predicates first, then state partitions.
        let expected = [block.clone(), block, balance.clone(), balance];
        let transaction = transaction.with_validity_predicates(submitted);
        let cloned = transaction.clone();
        assert!(core::ptr::eq(transaction.validity_conditions(), cloned.validity_conditions()));
        assert_eq!(cloned.validity_predicates().cloned().collect::<Vec<_>>(), expected);
        assert_eq!(cloned.validity_conditions().len(), 4);
        assert_eq!(cloned.validity_conditions().block().min(), Some(U256::from(10)));
        assert_eq!(transaction.size(), cloned.size());
        assert_eq!(
            transaction.size(),
            bare_size
                + core::mem::size_of::<crate::ValidityConditions>()
                + transaction.validity_conditions().heap_size()
        );
        assert_eq!(
            transaction.validity_conditions().heap_size(),
            4 * core::mem::size_of::<ValidityPredicate>(),
            "each predicate is stored once; submitted spare capacity is not retained"
        );
    }

    #[test]
    fn retains_validity_predicates() {
        let predicate = ValidityPredicate::Balance {
            address: Address::repeat_byte(1),
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(1),
        };
        let transaction =
            eip1559_pooled_with_fees(1, 2).with_validity_predicates(vec![predicate.clone()]);

        assert_eq!(transaction.validity_predicates().collect::<Vec<_>>(), [&predicate]);
        assert!(transaction.validity_conditions().contains(&predicate));
        let cloned = transaction.clone();
        assert!(core::ptr::eq(transaction.validity_conditions(), cloned.validity_conditions()));
    }
}
