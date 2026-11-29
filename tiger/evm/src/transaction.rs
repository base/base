//! Base transaction envelope for EVM2.

use alloy_consensus::Transaction;
use alloy_eips::eip2718::Typed2718;
use alloy_primitives::Bytes;
use base_common_consensus::{TxBaseSigned, TxDeposit};
use evm2::ethereum::TxEnvelope;

/// The Base transaction envelope: a deposit, a standard Ethereum transaction, or an enshrined
/// Base transaction.
#[derive(Clone, Debug)]
pub enum BaseTxEnvelope {
    /// An L1-originated deposit transaction.
    Deposit(TxDeposit),
    /// A standard, signed Ethereum transaction.
    Standard {
        /// The decoded standard transaction.
        tx: TxEnvelope,
        /// The EIP-2718 encoded bytes the transaction was decoded from, as posted to L1. Used
        /// to price the L1 data fee over the full transaction (matching the revm integration),
        /// which `TxEnvelope` alone cannot reproduce.
        enveloped: Bytes,
    },
    /// An enshrined Base transaction (type `0x79`, Everest onwards), executed by
    /// [`TxBaseExecutor`](crate::TxBaseExecutor).
    Base {
        /// The signed Base transaction.
        tx: TxBaseSigned,
        /// The EIP-2718 encoded bytes, which price the L1 data fee, the operator fee, and the
        /// Jovian DA footprint.
        enveloped: Bytes,
    },
}

impl BaseTxEnvelope {
    /// Builds a standard-transaction envelope from a decoded transaction and its EIP-2718
    /// encoded bytes.
    pub fn standard(tx: TxEnvelope, enveloped: Bytes) -> Self {
        // Empty enveloped bytes would make L1FeeParams::is_fee_exempt treat the transaction as
        // fee-exempt, silently zeroing the L1 data fee and operator fee — a consensus-level fee
        // miscalculation once this crate is wired into the node. This is an internal invariant that
        // must always hold, so enforce it in every build (not just debug) with a runtime assert.
        assert!(!enveloped.is_empty(), "standard tx must carry non-empty enveloped bytes");
        Self::Standard { tx, enveloped }
    }

    /// Builds a Base-transaction envelope from a signed Base transaction and its EIP-2718
    /// encoded bytes.
    pub fn base(tx: TxBaseSigned, enveloped: Bytes) -> Self {
        assert!(!enveloped.is_empty(), "Base tx must carry non-empty enveloped bytes");
        assert_eq!(enveloped[0], tx.ty(), "Base tx envelope must start with its type byte");
        Self::Base { tx, enveloped }
    }

    /// Returns the deposit transaction, if this envelope is a deposit.
    pub const fn as_deposit(&self) -> Option<&TxDeposit> {
        match self {
            Self::Deposit(tx) => Some(tx),
            Self::Standard { .. } | Self::Base { .. } => None,
        }
    }

    /// Returns whether this envelope is a deposit transaction.
    pub const fn is_deposit(&self) -> bool {
        matches!(self, Self::Deposit(_))
    }

    /// Returns the Base transaction, if this envelope is one.
    pub const fn as_base_tx(&self) -> Option<&TxBaseSigned> {
        match self {
            Self::Base { tx, .. } => Some(tx),
            Self::Deposit(_) | Self::Standard { .. } => None,
        }
    }

    /// Returns the transaction's gas limit.
    pub fn gas_limit(&self) -> u64 {
        match self {
            Self::Standard { tx, .. } => tx.gas_limit(),
            Self::Deposit(tx) => tx.gas_limit,
            Self::Base { tx, .. } => tx.gas_limit(),
        }
    }

    /// Returns the standard Ethereum transaction, if this envelope is a standard transaction.
    pub const fn as_standard(&self) -> Option<&TxEnvelope> {
        match self {
            Self::Standard { tx, .. } => Some(tx),
            Self::Deposit(_) | Self::Base { .. } => None,
        }
    }

    /// Returns the EIP-2718 encoded bytes of a standard or Base transaction. Deposits carry none:
    /// they pay no L1 fee and have no DA footprint.
    pub const fn enveloped(&self) -> Option<&Bytes> {
        match self {
            Self::Standard { enveloped, .. } | Self::Base { enveloped, .. } => Some(enveloped),
            Self::Deposit(_) => None,
        }
    }
}

impl Typed2718 for BaseTxEnvelope {
    fn ty(&self) -> u8 {
        match self {
            Self::Deposit(tx) => tx.ty(),
            Self::Standard { tx, .. } => tx.ty(),
            Self::Base { tx, .. } => tx.ty(),
        }
    }
}

impl From<TxDeposit> for BaseTxEnvelope {
    fn from(tx: TxDeposit) -> Self {
        Self::Deposit(tx)
    }
}

impl BaseTxEnvelope {
    /// The transaction inside, as the alloy fields the tracers read.
    fn inner(&self) -> &dyn Transaction {
        match self {
            Self::Deposit(tx) => tx,
            Self::Standard { tx, .. } => tx,
            Self::Base { tx, .. } => tx,
        }
    }
}

/// The inner transaction's fields, which the RPC tracers (evm2-inspectors) read.
impl Transaction for BaseTxEnvelope {
    fn chain_id(&self) -> Option<alloy_primitives::ChainId> {
        self.inner().chain_id()
    }
    fn nonce(&self) -> u64 {
        self.inner().nonce()
    }
    fn gas_limit(&self) -> u64 {
        self.inner().gas_limit()
    }
    fn gas_price(&self) -> Option<u128> {
        self.inner().gas_price()
    }
    fn max_fee_per_gas(&self) -> u128 {
        self.inner().max_fee_per_gas()
    }
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner().max_priority_fee_per_gas()
    }
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.inner().max_fee_per_blob_gas()
    }
    fn priority_fee_or_price(&self) -> u128 {
        self.inner().priority_fee_or_price()
    }
    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.inner().effective_gas_price(base_fee)
    }
    fn is_dynamic_fee(&self) -> bool {
        self.inner().is_dynamic_fee()
    }
    fn kind(&self) -> alloy_primitives::TxKind {
        self.inner().kind()
    }
    fn is_create(&self) -> bool {
        self.inner().is_create()
    }
    fn value(&self) -> alloy_primitives::U256 {
        self.inner().value()
    }
    fn input(&self) -> &Bytes {
        self.inner().input()
    }
    fn access_list(&self) -> Option<&alloy_eips::eip2930::AccessList> {
        self.inner().access_list()
    }
    fn blob_versioned_hashes(&self) -> Option<&[alloy_primitives::B256]> {
        self.inner().blob_versioned_hashes()
    }
    fn authorization_list(&self) -> Option<&[alloy_eips::eip7702::SignedAuthorization]> {
        self.inner().authorization_list()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, TxKind};
    use base_common_consensus::{BASE_TX_TYPE_ID, DEPOSIT_TX_TYPE_ID, TxBase};

    use super::*;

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

    #[test]
    fn base_tx_reports_type_byte_and_gas_limit() {
        let tx = TxBaseSigned::new(
            TxBase { gas_limit: 250_000, ..Default::default() },
            Bytes::new(),
            Bytes::new(),
        );
        let envelope = BaseTxEnvelope::base(tx, Bytes::from_static(&[BASE_TX_TYPE_ID, 0xc0]));
        assert_eq!(envelope.ty(), BASE_TX_TYPE_ID);
        assert!(envelope.as_base_tx().is_some());
        assert_eq!(envelope.gas_limit(), 250_000);
        // A Base transaction tx is neither a deposit nor a standard transaction.
        assert!(!envelope.is_deposit());
        assert!(envelope.as_standard().is_none());
        assert_eq!(envelope.enveloped().map(|bytes| bytes[0]), Some(BASE_TX_TYPE_ID));
    }
}
