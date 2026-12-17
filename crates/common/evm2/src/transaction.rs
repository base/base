//! Base transaction envelope for EVM2.

#[cfg(feature = "reth")]
use alloy_consensus::transaction::Recovered;
use alloy_consensus::{Transaction, TxEip8141};
#[cfg(feature = "reth")]
use alloy_eips::eip2718::WithEncoded;
use alloy_eips::{
    Encodable2718, eip2718::Typed2718, eip2930::AccessList, eip7702::SignedAuthorization,
};
use alloy_primitives::{B256, Bytes, ChainId, TxKind, U256};
use base_common_consensus::{BaseTxEnvelope as ConsensusTx, TxDeposit};
use evm2::ethereum::TxEnvelope;

use crate::SimulationEncoding;

/// The Base transaction envelope: a deposit or a standard Ethereum transaction.
#[derive(Clone, Debug)]
pub enum BaseTxEnvelope {
    /// An L1-originated deposit transaction.
    Deposit(TxDeposit),
    /// A standard, signed Ethereum transaction.
    Standard {
        /// The decoded standard transaction.
        tx: TxEnvelope,
        /// The EIP-2718 encoded bytes the transaction was decoded from, as posted to L1. Used
        /// to price the L1 data fee over the full transaction,
        /// which `TxEnvelope` alone cannot reproduce.
        enveloped: Bytes,
        /// Cached compressed length of the signed envelope, when supplied by the pool.
        fastlz_size: Option<u32>,
    },
}

impl BaseTxEnvelope {
    /// Converts a signed transaction, reusing the EIP-2718 bytes from the block or pool.
    pub fn from_encoded(tx: &ConsensusTx, encoded: Bytes) -> Self {
        let inner = match tx {
            ConsensusTx::Legacy(tx) => TxEnvelope::Legacy(tx.tx().clone()),
            ConsensusTx::Eip2930(tx) => TxEnvelope::Eip2930(tx.tx().clone()),
            ConsensusTx::Eip1559(tx) => TxEnvelope::Eip1559(tx.tx().clone()),
            ConsensusTx::Eip7702(tx) => TxEnvelope::from(tx.tx().clone()),
            ConsensusTx::Eip8141(tx) => TxEnvelope::Eip8141(tx.inner().clone()),
            ConsensusTx::Deposit(tx) => return Self::Deposit(tx.inner().clone()),
        };
        Self::standard(
            inner,
            if encoded.is_empty() { tx.simulation_encoded_2718() } else { encoded },
        )
    }

    /// Supplies the exact compressed length of the EIP-2718 bytes for fee pricing.
    pub const fn set_fastlz_size(&mut self, size: u32) {
        if let Self::Standard { fastlz_size, .. } = self {
            *fastlz_size = Some(size);
        }
    }

    /// Returns the cached `FastLZ` length if available.
    pub const fn fastlz_size(&self) -> Option<u32> {
        match self {
            Self::Standard { fastlz_size, .. } => *fastlz_size,
            Self::Deposit(_) => None,
        }
    }

    /// Wraps an unsigned RPC request for simulation without L1 fee charging.
    /// Fee-charged simulations use [`Self::from_encoded`] with an empty encoding instead.
    pub const fn simulation(tx: TxEnvelope) -> Self {
        Self::Standard { tx, enveloped: Bytes::new(), fastlz_size: None }
    }

    /// Builds a standard-transaction envelope from a decoded transaction and its EIP-2718
    /// encoded bytes.
    pub fn standard(tx: TxEnvelope, enveloped: Bytes) -> Self {
        // Empty bytes would silently exempt a signed transaction from L1 and operator fees.
        assert!(!enveloped.is_empty(), "standard tx must carry non-empty enveloped bytes");
        Self::Standard { tx, enveloped, fastlz_size: None }
    }

    /// Returns the deposit transaction, if this envelope is a deposit.
    pub const fn as_deposit(&self) -> Option<&TxDeposit> {
        match self {
            Self::Deposit(tx) => Some(tx),
            Self::Standard { .. } => None,
        }
    }

    /// Returns whether this envelope is a deposit transaction.
    pub const fn is_deposit(&self) -> bool {
        matches!(self, Self::Deposit(_))
    }

    /// Returns the transaction's gas limit.
    pub fn gas_limit(&self) -> u64 {
        Transaction::gas_limit(self)
    }

    /// Returns the standard Ethereum transaction, if this envelope is a standard transaction.
    pub const fn as_standard(&self) -> Option<&TxEnvelope> {
        match self {
            Self::Standard { tx, .. } => Some(tx),
            Self::Deposit(_) => None,
        }
    }

    /// Returns the standard transaction's EIP-2718 encoded bytes, if this envelope is a standard
    /// transaction.
    pub const fn enveloped(&self) -> Option<&Bytes> {
        match self {
            Self::Standard { enveloped, .. } => Some(enveloped),
            Self::Deposit(_) => None,
        }
    }
}

impl Typed2718 for BaseTxEnvelope {
    fn ty(&self) -> u8 {
        match self {
            Self::Deposit(tx) => tx.ty(),
            Self::Standard { tx, .. } => tx.ty(),
        }
    }
}

impl From<TxDeposit> for BaseTxEnvelope {
    fn from(tx: TxDeposit) -> Self {
        Self::Deposit(tx)
    }
}

impl From<&ConsensusTx> for BaseTxEnvelope {
    fn from(tx: &ConsensusTx) -> Self {
        if let ConsensusTx::Deposit(dep) = tx {
            return Self::Deposit(dep.inner().clone());
        }
        Self::from_encoded(tx, tx.encoded_2718().into())
    }
}

impl From<ConsensusTx> for BaseTxEnvelope {
    fn from(tx: ConsensusTx) -> Self {
        Self::from(&tx)
    }
}

#[cfg(feature = "reth")]
impl reth_evm::FromRecoveredTx<ConsensusTx> for BaseTxEnvelope {
    fn from_recovered_tx(tx: Recovered<ConsensusTx>) -> Self {
        Self::from(tx.inner())
    }
}

#[cfg(feature = "reth")]
impl reth_evm::FromTxWithEncoded<ConsensusTx> for BaseTxEnvelope {
    fn from_tx_with_encoded(tx: WithEncoded<Recovered<ConsensusTx>>) -> Self {
        let (encoded, tx) = tx.split();
        Self::from_encoded(tx.inner(), encoded)
    }
}

#[cfg(feature = "reth")]
impl reth_evm::TransactionEnvMut for BaseTxEnvelope {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        match self {
            Self::Deposit(tx) => tx.gas_limit = gas_limit,
            Self::Standard { tx, .. } => tx.set_gas_limit(gas_limit),
        }
    }

    fn set_access_list(&mut self, access_list: AccessList) {
        if let Self::Standard { tx, .. } = self {
            tx.set_access_list(access_list)
        }
    }
}

impl Transaction for BaseTxEnvelope {
    fn frame_transaction(&self) -> Option<&TxEip8141> {
        self.as_standard()?.as_eip8141()
    }

    fn max_fee_per_gas_u256(&self) -> U256 {
        match self {
            Self::Deposit(tx) => tx.max_fee_per_gas_u256(),
            Self::Standard { tx, .. } => tx.max_fee_per_gas_u256(),
        }
    }

    fn max_priority_fee_per_gas_u256(&self) -> Option<U256> {
        match self {
            Self::Deposit(tx) => tx.max_priority_fee_per_gas_u256(),
            Self::Standard { tx, .. } => tx.max_priority_fee_per_gas_u256(),
        }
    }

    fn max_fee_per_blob_gas_u256(&self) -> Option<U256> {
        match self {
            Self::Deposit(tx) => tx.max_fee_per_blob_gas_u256(),
            Self::Standard { tx, .. } => tx.max_fee_per_blob_gas_u256(),
        }
    }

    fn priority_fee_or_price_u256(&self) -> U256 {
        match self {
            Self::Deposit(tx) => tx.priority_fee_or_price_u256(),
            Self::Standard { tx, .. } => tx.priority_fee_or_price_u256(),
        }
    }

    fn effective_gas_price_u256(&self, base_fee: Option<u64>) -> U256 {
        match self {
            Self::Deposit(tx) => tx.effective_gas_price_u256(base_fee),
            Self::Standard { tx, .. } => tx.effective_gas_price_u256(base_fee),
        }
    }

    fn chain_id(&self) -> Option<ChainId> {
        match self {
            Self::Deposit(tx) => tx.chain_id(),
            Self::Standard { tx, .. } => tx.chain_id(),
        }
    }

    fn nonce(&self) -> u64 {
        match self {
            Self::Deposit(tx) => tx.nonce(),
            Self::Standard { tx, .. } => tx.nonce(),
        }
    }

    fn gas_limit(&self) -> u64 {
        match self {
            Self::Deposit(tx) => tx.gas_limit(),
            Self::Standard { tx, .. } => tx.gas_limit(),
        }
    }

    fn gas_price(&self) -> Option<u128> {
        match self {
            Self::Deposit(tx) => tx.gas_price(),
            Self::Standard { tx, .. } => tx.gas_price(),
        }
    }

    fn max_fee_per_gas(&self) -> u128 {
        match self {
            Self::Deposit(tx) => tx.max_fee_per_gas(),
            Self::Standard { tx, .. } => tx.max_fee_per_gas(),
        }
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        match self {
            Self::Deposit(tx) => tx.max_priority_fee_per_gas(),
            Self::Standard { tx, .. } => tx.max_priority_fee_per_gas(),
        }
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        match self {
            Self::Deposit(tx) => tx.max_fee_per_blob_gas(),
            Self::Standard { tx, .. } => tx.max_fee_per_blob_gas(),
        }
    }

    fn priority_fee_or_price(&self) -> u128 {
        match self {
            Self::Deposit(tx) => tx.priority_fee_or_price(),
            Self::Standard { tx, .. } => tx.priority_fee_or_price(),
        }
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        match self {
            Self::Deposit(tx) => tx.effective_gas_price(base_fee),
            Self::Standard { tx, .. } => tx.effective_gas_price(base_fee),
        }
    }

    fn is_dynamic_fee(&self) -> bool {
        match self {
            Self::Deposit(tx) => tx.is_dynamic_fee(),
            Self::Standard { tx, .. } => tx.is_dynamic_fee(),
        }
    }

    fn kind(&self) -> TxKind {
        match self {
            Self::Deposit(tx) => tx.kind(),
            Self::Standard { tx, .. } => tx.kind(),
        }
    }

    fn is_create(&self) -> bool {
        match self {
            Self::Deposit(tx) => tx.is_create(),
            Self::Standard { tx, .. } => tx.is_create(),
        }
    }

    fn value(&self) -> U256 {
        match self {
            Self::Deposit(tx) => tx.value(),
            Self::Standard { tx, .. } => tx.value(),
        }
    }

    fn input(&self) -> &Bytes {
        match self {
            Self::Deposit(tx) => tx.input(),
            Self::Standard { tx, .. } => tx.input(),
        }
    }

    fn access_list(&self) -> Option<&AccessList> {
        match self {
            Self::Deposit(tx) => tx.access_list(),
            Self::Standard { tx, .. } => tx.access_list(),
        }
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        match self {
            Self::Deposit(tx) => tx.blob_versioned_hashes(),
            Self::Standard { tx, .. } => tx.blob_versioned_hashes(),
        }
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        match self {
            Self::Deposit(tx) => tx.authorization_list(),
            Self::Standard { tx, .. } => tx.authorization_list(),
        }
    }
}
#[cfg(test)]
mod tests {
    use alloy_consensus::{Signed, TxEip1559};
    use alloy_primitives::{Address, Signature, TxKind};
    use base_common_consensus::DEPOSIT_TX_TYPE_ID;

    use super::*;

    #[test]
    fn signed_and_simulated_envelopes_use_distinct_pricing_bytes() {
        let tx = ConsensusTx::Eip1559(Signed::new_unhashed(
            TxEip1559::default(),
            Signature::new(U256::ONE, U256::ONE, false),
        ));
        let encoded = Bytes::from(tx.encoded_2718());
        let executable = BaseTxEnvelope::from(&tx);
        assert_eq!(executable.enveloped(), Some(&encoded));
        let simulated = BaseTxEnvelope::from_encoded(&tx, Bytes::new());
        assert_eq!(simulated.enveloped(), Some(&tx.simulation_encoded_2718()));
        assert!(simulated.enveloped().unwrap().len() > encoded.len());
    }

    fn sample_deposit() -> TxDeposit {
        TxDeposit {
            from: Address::repeat_byte(0x11),
            to: TxKind::Call(Address::repeat_byte(0x22)),
            gas_limit: 100_000,
            ..Default::default()
        }
    }

    #[test]
    fn deposit_reports_type_byte() {
        let tx = BaseTxEnvelope::Deposit(sample_deposit());
        assert_eq!(tx.ty(), DEPOSIT_TX_TYPE_ID);
        assert!(tx.is_deposit());
        assert!(tx.as_deposit().is_some());
    }
}
