//! Base transaction abstraction containing the `[BaseTxTr]` trait and corresponding `[BaseTransaction]` type.

use alloc::vec;
use core::cmp::min;

use alloy_eips::{Encodable2718, Typed2718};
use alloy_evm::{FromRecoveredTx, FromTxWithEncoded, tx::IntoTxEnv};
use base_common_consensus::{BaseTxEnvelope, TxDeposit};
use revm::{
    context::TxEnv,
    context_interface::{either::Either, transaction::Transaction},
    handler::SystemCallTx,
    primitives::{Address, B256, Bytes, TxKind, U256},
};

use crate::{
    BASE_TRANSACTION_TYPE, BaseTransactionBuilder, BaseTxTr, DEPOSIT_TRANSACTION_TYPE,
    DepositTransactionParts, TxBaseTransactionParts,
};

/// Base transaction.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BaseTransaction<T: Transaction> {
    /// Base transaction fields.
    pub base: T,
    /// An enveloped EIP-2718 typed transaction
    ///
    /// This is used to compute the L1 tx cost using the L1 block info, as
    /// opposed to requiring downstream apps to compute the cost
    /// externally.
    pub enveloped_tx: Option<Bytes>,
    /// `FastLZ` compressed size of `enveloped_tx`, when already computed.
    ///
    /// Lets the L1 cost reuse a size computed earlier (for example for the Jovian DA
    /// footprint) instead of recompressing. Must equal `flz_compress_len(enveloped_tx)`; `None`
    /// means it is computed on demand.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub enveloped_tx_fastlz_size: Option<u32>,
    /// Deposit transaction parts.
    pub deposit: DepositTransactionParts,
    /// Base transaction parts.
    ///
    /// `Some` only for Base transactions, carrying the full signed envelope
    /// the handler needs to run the authorize → apply → execute pipeline (the
    /// `base` `TxEnv` is only a placeholder projection for such transactions).
    pub base_tx: Option<TxBaseTransactionParts>,
}

/// Ignores `enveloped_tx_fastlz_size`, a cache derived from `enveloped_tx`.
impl<T: Transaction + PartialEq> PartialEq for BaseTransaction<T> {
    fn eq(&self, other: &Self) -> bool {
        self.base == other.base
            && self.enveloped_tx == other.enveloped_tx
            && self.deposit == other.deposit
            && self.base_tx == other.base_tx
    }
}

impl<T: Transaction + Eq> Eq for BaseTransaction<T> {}

impl<T: Transaction> AsRef<T> for BaseTransaction<T> {
    fn as_ref(&self) -> &T {
        &self.base
    }
}

impl<T: Transaction> BaseTransaction<T> {
    /// Create a new Base transaction.
    pub fn new(base: T) -> Self {
        Self {
            base,
            enveloped_tx: None,
            enveloped_tx_fastlz_size: None,
            deposit: DepositTransactionParts::default(),
            base_tx: None,
        }
    }
}

impl BaseTransaction<TxEnv> {
    /// Create a new Base transaction.
    pub fn builder() -> BaseTransactionBuilder {
        BaseTransactionBuilder::new()
    }
}

impl Default for BaseTransaction<TxEnv> {
    fn default() -> Self {
        Self {
            base: TxEnv::default(),
            enveloped_tx: Some(vec![0x00].into()),
            enveloped_tx_fastlz_size: None,
            deposit: DepositTransactionParts::default(),
            base_tx: None,
        }
    }
}

impl<TX: Transaction + SystemCallTx> SystemCallTx for BaseTransaction<TX> {
    fn new_system_tx_with_caller(
        caller: Address,
        system_contract_address: Address,
        data: Bytes,
    ) -> Self {
        let mut tx =
            Self::new(TX::new_system_tx_with_caller(caller, system_contract_address, data));

        tx.enveloped_tx = Some(Bytes::default());

        tx
    }
}

impl<T: Transaction> Transaction for BaseTransaction<T> {
    type AccessListItem<'a>
        = T::AccessListItem<'a>
    where
        T: 'a;
    type Authorization<'a>
        = T::Authorization<'a>
    where
        T: 'a;

    fn tx_type(&self) -> u8 {
        // If this is a deposit transaction (has source_hash set), return deposit type
        if self.deposit.source_hash != B256::ZERO {
            DEPOSIT_TRANSACTION_TYPE
        } else if self.base_tx.is_some() {
            BASE_TRANSACTION_TYPE
        } else {
            self.base.tx_type()
        }
    }

    fn caller(&self) -> Address {
        self.base.caller()
    }

    fn gas_limit(&self) -> u64 {
        self.base.gas_limit()
    }

    fn value(&self) -> U256 {
        // Base transactions have no top-level value; the base env is a
        // placeholder and any per-call value lives in the signed envelope.
        debug_assert!(
            self.base_tx.is_none(),
            "value() called on a Base transaction; use the signed envelope"
        );
        self.base.value()
    }

    fn input(&self) -> &Bytes {
        // Base transactions have no top-level input; see `value`.
        debug_assert!(
            self.base_tx.is_none(),
            "input() called on a Base transaction; use the signed envelope"
        );
        self.base.input()
    }

    fn nonce(&self) -> u64 {
        // Base transactions use a 2D nonce; the base env carries only
        // `nonce_sequence` and drops `nonce_key`, so this is a misleading
        // placeholder (see `value`). Use the signed envelope.
        debug_assert!(
            self.base_tx.is_none(),
            "nonce() called on a Base transaction; use the signed envelope"
        );
        self.base.nonce()
    }

    fn kind(&self) -> TxKind {
        // Base transactions have no single call target; see `value`.
        debug_assert!(
            self.base_tx.is_none(),
            "kind() called on a Base transaction; use the signed envelope"
        );
        self.base.kind()
    }

    fn chain_id(&self) -> Option<u64> {
        self.base.chain_id()
    }

    fn access_list(&self) -> Option<impl Iterator<Item = Self::AccessListItem<'_>>> {
        self.base.access_list()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.base.max_priority_fee_per_gas()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.base.max_fee_per_gas()
    }

    fn gas_price(&self) -> u128 {
        self.base.gas_price()
    }

    fn blob_versioned_hashes(&self) -> &[B256] {
        self.base.blob_versioned_hashes()
    }

    fn max_fee_per_blob_gas(&self) -> u128 {
        self.base.max_fee_per_blob_gas()
    }

    fn effective_gas_price(&self, base_fee: u128) -> u128 {
        // Deposit transactions use gas_price directly
        if self.tx_type() == DEPOSIT_TRANSACTION_TYPE {
            return self.gas_price();
        }
        // The Base transaction placeholder env keeps the legacy `tx_type`, which would
        // report `gas_price` (the fee cap) unchanged; price it as EIP-1559.
        if self.base_tx.is_some() {
            let tip = self.max_priority_fee_per_gas().unwrap_or_default();
            return min(self.gas_price(), base_fee.saturating_add(tip));
        }
        self.base.effective_gas_price(base_fee)
    }

    fn authorization_list_len(&self) -> usize {
        self.base.authorization_list_len()
    }

    fn authorization_list(&self) -> impl Iterator<Item = Self::Authorization<'_>> {
        self.base.authorization_list()
    }
}

impl<T: Transaction> BaseTxTr for BaseTransaction<T> {
    fn enveloped_tx(&self) -> Option<&Bytes> {
        self.enveloped_tx.as_ref()
    }

    fn enveloped_tx_fastlz_size(&self) -> Option<u32> {
        self.enveloped_tx_fastlz_size
    }

    fn source_hash(&self) -> Option<B256> {
        if self.tx_type() != DEPOSIT_TRANSACTION_TYPE {
            return None;
        }
        Some(self.deposit.source_hash)
    }

    fn mint(&self) -> Option<u128> {
        self.deposit.mint
    }

    fn is_system_transaction(&self) -> bool {
        self.deposit.is_system_transaction
    }

    fn base_tx_parts(&self) -> Option<&TxBaseTransactionParts> {
        self.base_tx.as_ref()
    }
}

impl<T> IntoTxEnv<Self> for BaseTransaction<T>
where
    T: Transaction,
{
    fn into_tx_env(self) -> Self {
        self
    }
}

#[cfg(feature = "reth")]
impl<T: reth_evm::TransactionEnvMut> reth_evm::TransactionEnvMut for BaseTransaction<T> {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.base.set_gas_limit(gas_limit);
    }

    fn set_nonce(&mut self, nonce: u64) {
        self.base.set_nonce(nonce);
    }

    fn set_access_list(&mut self, access_list: revm::context_interface::transaction::AccessList) {
        self.base.set_access_list(access_list);
    }
}

impl FromRecoveredTx<BaseTxEnvelope> for BaseTransaction<TxEnv> {
    fn from_recovered_tx(tx: &BaseTxEnvelope, sender: Address) -> Self {
        let encoded = tx.encoded_2718();
        Self::from_encoded_tx(tx, sender, encoded.into())
    }
}

impl FromTxWithEncoded<BaseTxEnvelope> for BaseTransaction<TxEnv> {
    fn from_encoded_tx(tx: &BaseTxEnvelope, caller: Address, encoded: Bytes) -> Self {
        match tx {
            BaseTxEnvelope::Legacy(tx) => Self {
                base: TxEnv::from_recovered_tx(tx.tx(), caller),
                enveloped_tx: Some(encoded),
                enveloped_tx_fastlz_size: None,
                deposit: Default::default(),
                base_tx: None,
            },
            BaseTxEnvelope::Eip1559(tx) => Self {
                base: TxEnv::from_recovered_tx(tx.tx(), caller),
                enveloped_tx: Some(encoded),
                enveloped_tx_fastlz_size: None,
                deposit: Default::default(),
                base_tx: None,
            },
            BaseTxEnvelope::Eip2930(tx) => Self {
                base: TxEnv::from_recovered_tx(tx.tx(), caller),
                enveloped_tx: Some(encoded),
                enveloped_tx_fastlz_size: None,
                deposit: Default::default(),
                base_tx: None,
            },
            BaseTxEnvelope::Eip7702(tx) => {
                // The authorizations stay signed: the EVM recovers each authority only when
                // it applies that authorization, after the transaction passed validation
                // (nonce, balance, gas). `TxEnv::from_recovered_tx` would recover them all
                // up front, a cost a transaction that then fails validation never pays for.
                let inner = tx.tx();
                let base = TxEnv {
                    tx_type: inner.ty(),
                    caller,
                    gas_limit: inner.gas_limit,
                    gas_price: inner.max_fee_per_gas,
                    kind: TxKind::Call(inner.to),
                    value: inner.value,
                    data: inner.input.clone(),
                    nonce: inner.nonce,
                    chain_id: Some(inner.chain_id),
                    gas_priority_fee: Some(inner.max_priority_fee_per_gas),
                    access_list: inner.access_list.clone(),
                    authorization_list: inner
                        .authorization_list
                        .iter()
                        .cloned()
                        .map(Either::Left)
                        .collect(),
                    ..Default::default()
                };
                Self {
                    base,
                    enveloped_tx: Some(encoded),
                    enveloped_tx_fastlz_size: None,
                    deposit: Default::default(),
                    base_tx: None,
                }
            }
            BaseTxEnvelope::Base(signed) => {
                // A Base transaction has no single call to project into a
                // `TxEnv`. The `base` env is a placeholder carrying only the
                // fields shared by every transaction (caller, gas, fee caps,
                // chain id); execution is driven from the signed envelope in
                // `base_tx` by [`TxBaseExecutor`], not from this `TxEnv`.
                //
                // Consequently the `Transaction` accessors backed by the base
                // env that have no Base transaction analogue — `kind`, `value`, and
                // `input` — return `TxEnv` defaults (a zero-address call, zero
                // value, empty input) for a Base transaction and must not be
                // relied on for execution. `gas_price` carries the fee cap, and
                // `BaseTransaction::effective_gas_price` prices it as EIP-1559
                // (what the `GASPRICE` opcode reports). The handler routes
                // Base transactions to the executor before any of these are hit
                // (see `BaseEvm::transact_raw`).
                //
                // `signed.clone()` is required because `from_encoded_tx` borrows
                // the envelope by shared reference (signature inherited from
                // alloy-evm). The clone deep-copies the account-change and call
                // vectors; the auth blobs are ref-counted `Bytes`.
                let inner = signed.tx();
                let base = TxEnv {
                    caller,
                    gas_limit: inner.gas_limit,
                    gas_price: inner.max_fee_per_gas,
                    gas_priority_fee: Some(inner.max_priority_fee_per_gas),
                    chain_id: Some(inner.chain_id),
                    nonce: inner.nonce_sequence,
                    ..Default::default()
                };
                Self {
                    base,
                    enveloped_tx: Some(encoded),
                    enveloped_tx_fastlz_size: None,
                    deposit: Default::default(),
                    base_tx: Some(TxBaseTransactionParts::new(signed.clone())),
                }
            }
            BaseTxEnvelope::Deposit(tx) => Self::from_encoded_tx(tx.inner(), caller, encoded),
        }
    }
}

impl FromRecoveredTx<TxDeposit> for BaseTransaction<TxEnv> {
    fn from_recovered_tx(tx: &TxDeposit, sender: Address) -> Self {
        let encoded = tx.encoded_2718();
        Self::from_encoded_tx(tx, sender, encoded.into())
    }
}

impl FromTxWithEncoded<TxDeposit> for BaseTransaction<TxEnv> {
    fn from_encoded_tx(tx: &TxDeposit, caller: Address, encoded: Bytes) -> Self {
        let base = TxEnv::from_recovered_tx(tx, caller);
        let deposit = DepositTransactionParts {
            source_hash: tx.source_hash,
            mint: Some(tx.mint),
            is_system_transaction: tx.is_system_transaction,
        };
        Self {
            base,
            enveloped_tx: Some(encoded),
            enveloped_tx_fastlz_size: None,
            deposit,
            base_tx: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, Signed, TxEip7702};
    use alloy_eips::{
        Encodable2718,
        eip2930::{AccessList, AccessListItem},
        eip7702::{Authorization, SignedAuthorization, constants::SECP256K1N_HALF},
    };
    use alloy_evm::Evm;
    use alloy_primitives::{Signature, address, bytes, keccak256};
    use base_common_consensus::{BaseTxEnvelope, Call, TxBase, TxBaseSigned};
    use k256::ecdsa::SigningKey;
    use revm::{
        context::{BlockEnv, CfgEnv, Context},
        context_interface::Transaction,
        database::InMemoryDB,
        inspector::NoOpInspector,
        primitives::{Address, B256, Bytes},
        state::{AccountInfo, Bytecode},
    };

    use super::*;
    use crate::{BaseSpecId, BaseUpgrade, Builder, DefaultBase};

    #[test]
    fn test_deposit_transaction_fields() {
        let base_tx = TxEnv::builder().gas_limit(10).gas_price(100).gas_priority_fee(Some(5));

        let base_tx = BaseTransaction::builder()
            .base(base_tx)
            .enveloped_tx(None)
            .not_system_transaction()
            .mint(0u128)
            .source_hash(B256::from([1u8; 32]))
            .build()
            .unwrap();
        // Verify transaction type (deposit transactions should have tx_type based on BaseSpecId)
        // The tx_type is derived from the transaction structure, not set manually
        // Verify common fields access
        assert_eq!(base_tx.gas_limit(), 10);
        assert_eq!(base_tx.kind(), revm::primitives::TxKind::Call(Address::ZERO));
        // Verify gas related calculations - deposit transactions use gas_price for effective gas price
        assert_eq!(base_tx.effective_gas_price(90), 100);
        assert_eq!(base_tx.max_fee_per_gas(), 100);
    }

    /// A Base transaction envelope projects to a placeholder `TxEnv` carrying the shared
    /// fields, reports the Base transaction type, and retains the full signed
    /// envelope in `base_tx` for the handler.
    #[test]
    fn from_encoded_base_tx_populates_parts() {
        let inner = TxBase {
            chain_id: 8453,
            gas_limit: 250_000,
            max_fee_per_gas: 5_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            nonce_sequence: 7,
            ..Default::default()
        };
        let signed = TxBaseSigned::new(inner, Bytes::from(vec![0u8; 65]), Bytes::new());
        let envelope = BaseTxEnvelope::Base(signed.clone());
        let caller = Address::with_last_byte(0xab);
        let encoded: Bytes = envelope.encoded_2718().into();

        let tx = BaseTransaction::from_encoded_tx(&envelope, caller, encoded);

        assert_eq!(tx.tx_type(), BASE_TRANSACTION_TYPE);
        assert!(tx.is_base_tx());
        assert_eq!(tx.base_tx_parts().map(|p| &p.signed), Some(&signed));
        assert_eq!(tx.caller(), caller);
        assert_eq!(tx.gas_limit(), 250_000);
        assert_eq!(tx.chain_id(), Some(8453));
        assert_eq!(tx.max_fee_per_gas(), 5_000_000_000);
        // `nonce()` is a guarded placeholder for Base transactions (it drops `nonce_key`);
        // assert the projection on the base env directly to avoid the guard.
        assert_eq!(tx.base.nonce(), 7);
    }

    /// `GASPRICE` inside a Base transaction call reports the EIP-1559 effective gas
    /// price `min(max_fee, base_fee + max_priority_fee)` that the payer is
    /// charged, not the `max_fee_per_gas` cap.
    #[cfg(feature = "std")]
    #[test]
    fn base_tx_gasprice_opcode_reports_effective_gas_price() {
        const BASE_FEE: u64 = 1_000_000_000;
        const MAX_PRIORITY_FEE: u128 = 7;
        const MAX_FEE: u128 = 5_000_000_000;
        let probe = address!("0x00000000000000000000000000000000000000e1");
        // GASPRICE PUSH1 0 SSTORE STOP
        let probe_code = bytes!("3a60005500");

        let key = SigningKey::from_slice(&[0x31; 32]).unwrap();
        let point = key.verifying_key().to_encoded_point(false);
        let sender = Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..]);
        let tx = TxBase {
            chain_id: 8453,
            max_priority_fee_per_gas: MAX_PRIORITY_FEE,
            max_fee_per_gas: MAX_FEE,
            gas_limit: 1_000_000,
            calls: vec![vec![Call { to: probe, value: U256::ZERO, data: Bytes::new() }]],
            ..Default::default()
        };
        let (signature, recid) =
            key.sign_prehash_recoverable(tx.sender_signature_hash().as_slice()).unwrap();
        let mut sender_auth = signature.to_bytes().to_vec();
        sender_auth.push(recid.to_byte() + 27);
        let envelope =
            BaseTxEnvelope::Base(TxBaseSigned::new(tx, sender_auth.into(), Bytes::new()));

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u64).pow(U256::from(18u64)), ..Default::default() },
        );
        db.insert_account_info(
            probe,
            AccountInfo {
                code_hash: keccak256(&probe_code),
                code: Some(Bytecode::new_raw(probe_code)),
                ..Default::default()
            },
        );
        let mut evm = Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest)).with_chain_id(8453),
            )
            .with_block(BlockEnv { basefee: BASE_FEE, ..Default::default() })
            .build_with_inspector(NoOpInspector);
        let outcome = evm
            .transact_raw(BaseTransaction::from_recovered_tx(&envelope, sender))
            .expect("Base tx should execute");

        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        let seen = outcome.state[&probe].storage[&U256::ZERO].present_value;
        assert_eq!(seen, U256::from(u128::from(BASE_FEE) + MAX_PRIORITY_FEE));
    }

    /// An EIP-7702 envelope carries its authorizations signed; the EVM recovers each authority
    /// when it applies it, so a valid authorization delegates its signer's account.
    #[cfg(feature = "std")]
    #[test]
    fn eip7702_envelope_delegates_recovered_authority() {
        fn address_of(key: &SigningKey) -> Address {
            let point = key.verifying_key().to_encoded_point(false);
            Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
        }
        fn sign(key: &SigningKey, hash: B256) -> Signature {
            let (signature, recid) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
            Signature::from_signature_and_parity(signature, recid.is_y_odd())
        }
        let delegate = address!("0x00000000000000000000000000000000000000dd");
        let sender_key = SigningKey::from_slice(&[0x41; 32]).unwrap();
        let authority_key = SigningKey::from_slice(&[0x42; 32]).unwrap();
        let (sender, authority) = (address_of(&sender_key), address_of(&authority_key));

        let authorization =
            Authorization { chain_id: U256::from(8453), address: delegate, nonce: 0 };
        let signature = sign(&authority_key, authorization.signature_hash());
        let tx = TxEip7702 {
            chain_id: 8453,
            nonce: 0,
            gas_limit: 100_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1,
            to: Address::repeat_byte(0xbb),
            authorization_list: vec![authorization.into_signed(signature)],
            ..Default::default()
        };
        let signature = sign(&sender_key, tx.signature_hash());
        let envelope = BaseTxEnvelope::Eip7702(Signed::new_unhashed(tx, signature));

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u64).pow(U256::from(18u64)), ..Default::default() },
        );
        let mut evm = Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest)).with_chain_id(8453),
            )
            .with_block(BlockEnv { basefee: 1, ..Default::default() })
            .build_with_inspector(NoOpInspector);
        let outcome = evm
            .transact_raw(BaseTransaction::from_recovered_tx(&envelope, sender))
            .expect("EIP-7702 tx should execute");

        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        let code = outcome.state[&authority].info.code.as_ref().expect("authority has code");
        assert_eq!(code.eip7702_address(), Some(delegate));
    }

    /// The lazy authority recovery gives the same execution as alloy-evm's eager one, for
    /// valid authorizations and for each way one fails: a parity above 1, a high `s`, another
    /// chain, a nonce that does not match, the largest nonce. Same result (gas used, refund,
    /// output), same state; and the env differs only in how the list carries its authorities.
    #[cfg(feature = "std")]
    #[test]
    fn eip7702_lazy_recovery_executes_as_eager_recovery() {
        fn address_of(key: &SigningKey) -> Address {
            let point = key.verifying_key().to_encoded_point(false);
            Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
        }
        fn sign(key: &SigningKey, hash: B256) -> Signature {
            let (signature, recid) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
            Signature::from_signature_and_parity(signature, recid.is_y_odd())
        }
        let delegate = address!("0x00000000000000000000000000000000000000dd");
        let sender_key = SigningKey::from_slice(&[0x41; 32]).unwrap();
        let keys: Vec<SigningKey> =
            (0x50..0x57).map(|byte| SigningKey::from_slice(&[byte; 32]).unwrap()).collect();
        let authorize = |key: &SigningKey, chain_id: u64, nonce: u64| {
            let authorization =
                Authorization { chain_id: U256::from(chain_id), address: delegate, nonce };
            let signature = sign(key, authorization.signature_hash());
            authorization.into_signed(signature)
        };
        let high_s = {
            let low = authorize(&keys[2], 8453, 0);
            let n = SECP256K1N_HALF * U256::from(2) + U256::from(1);
            SignedAuthorization::new_unchecked(
                low.inner().clone(),
                1 - low.y_parity(),
                low.r(),
                n - low.s(),
            )
        };
        let bad_parity = {
            let valid = authorize(&keys[3], 8453, 0);
            SignedAuthorization::new_unchecked(valid.inner().clone(), 2, valid.r(), valid.s())
        };
        let authorization_list = vec![
            // Applied: an existing account on this chain, and a new one on any chain.
            authorize(&keys[0], 8453, 0),
            authorize(&keys[1], 0, 0),
            high_s,
            bad_parity,
            authorize(&keys[4], 1, 0),
            authorize(&keys[5], 8453, 7),
            authorize(&keys[6], 8453, u64::MAX),
        ];
        let tx = TxEip7702 {
            chain_id: 8453,
            nonce: 0,
            gas_limit: 500_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1,
            to: Address::repeat_byte(0xbb),
            value: U256::from(3),
            input: Bytes::from_static(&[0xca, 0xfe]),
            access_list: AccessList(vec![AccessListItem {
                address: Address::repeat_byte(0xcc),
                storage_keys: vec![B256::repeat_byte(0x01)],
            }]),
            authorization_list,
        };
        let sender = address_of(&sender_key);
        let signature = sign(&sender_key, tx.signature_hash());
        let envelope = BaseTxEnvelope::Eip7702(Signed::new_unhashed(tx, signature));
        let BaseTxEnvelope::Eip7702(signed) = &envelope else { unreachable!() };

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u64).pow(U256::from(18u64)), ..Default::default() },
        );
        db.insert_account_info(
            address_of(&keys[0]),
            AccountInfo { balance: U256::from(1), ..Default::default() },
        );
        let execute = |upgrade: BaseUpgrade, tx: BaseTransaction<TxEnv>| {
            Context::base()
                .with_db(db.clone())
                .with_cfg(CfgEnv::new_with_spec(BaseSpecId::new(upgrade)).with_chain_id(8453))
                .with_block(BlockEnv { basefee: 1, ..Default::default() })
                .build_with_inspector(NoOpInspector)
                .transact_raw(tx)
                .expect("EIP-7702 tx should execute")
        };
        let lazy = BaseTransaction::from_recovered_tx(&envelope, sender);
        let eager =
            BaseTransaction { base: TxEnv::from_recovered_tx(signed.tx(), sender), ..lazy.clone() };
        let without_authorities =
            |env: &TxEnv| TxEnv { authorization_list: Vec::new(), ..env.clone() };
        assert_eq!(without_authorities(&lazy.base), without_authorities(&eager.base));

        // Before Everest the refund lowers the gas used; from Everest the gas limit is billed.
        for upgrade in [BaseUpgrade::Jovian, BaseUpgrade::Everest] {
            let (lazy, eager) = (execute(upgrade, lazy.clone()), execute(upgrade, eager.clone()));

            assert!(lazy.result.is_success(), "expected success, got {:?}", lazy.result);
            assert_eq!(lazy.result, eager.result, "{upgrade:?}");
            assert_eq!(lazy.state, eager.state, "{upgrade:?}");
            let delegated = |key: &SigningKey| {
                let account = lazy.state.get(&address_of(key))?;
                account.info.code.as_ref()?.eip7702_address()
            };
            assert_eq!(
                keys.iter().map(delegated).collect::<Vec<_>>(),
                [Some(delegate), Some(delegate), None, None, None, None, None],
                "{upgrade:?}"
            );
            if upgrade == BaseUpgrade::Jovian {
                assert!(lazy.result.gas().final_refunded() > 0, "the existing authority refunds");
            }
        }
    }
}
