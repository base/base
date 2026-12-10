//! Sender authorization for off-chain validity predicates.

use alloy_consensus::Transaction;
use alloy_primitives::{Address, B256, Signature, U256};
use alloy_sol_types::{SolStruct, eip712_domain};
use reth_primitives_traits::SignerRecoverable;
use reth_transaction_pool::PoolTransaction;

use crate::{
    BasePooledTransaction, Eip712ValidityAuthorization, Eip712ValidityPredicate,
    TransactionValidity, ValidityPredicate, ValiditySignatureMode,
};

/// Failure to authorize a validity sidecar with the transaction sender's key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidityAuthorizationError {
    /// Non-empty predicates require a sender signature.
    #[error("validity predicates require a sender signature")]
    MissingSignature,
    /// A signature without any predicates is not a valid sidecar.
    #[error("validity signature requires non-empty predicates")]
    UnexpectedSignature,
    /// Deposits and unprotected legacy transactions have no signing domain.
    #[error("signed validity predicates require a chain-protected transaction")]
    MissingChainId,
    /// The signature is malformed, non-canonical, or belongs to another key.
    #[error("invalid validity signature: must be signed by the transaction sender")]
    InvalidSignature,
}

impl ValidityAuthorizationError {
    /// Returns a stable, low-cardinality metric and RPC rejection reason.
    pub const fn as_label(&self) -> &'static str {
        match self {
            Self::MissingSignature => "missing",
            Self::UnexpectedSignature => "unexpected",
            Self::MissingChainId => "missing_chain_id",
            Self::InvalidSignature => "invalid",
        }
    }
}

/// EIP-712 signing and verification for transaction validity sidecars.
#[derive(Debug)]
pub struct ValidityAuthorization;

impl ValidityAuthorization {
    /// Validates a sidecar at raw ingress after `recover_raw_transaction` has
    /// recovered the sender. Never use this for a sender supplied on the wire.
    pub fn validate_recovered(
        tx: &BasePooledTransaction,
        sidecar: TransactionValidity,
        mode: ValiditySignatureMode,
    ) -> Result<TransactionValidity, ValidityAuthorizationError> {
        mode.check(!sidecar.validity.is_empty(), sidecar.validity_signature.as_ref())?;
        Self::verify(tx, &sidecar.validity, sidecar.validity_signature.as_ref(), mode)?;
        Ok(sidecar)
    }

    /// Validates a sidecar at the builder insert RPC, where the sender is a wire field.
    ///
    /// `base_insertValidatedTransaction` carries a pre-recovered sender instead of the
    /// envelope's own, so a signature that verifies against the wire sender proves only that
    /// some key authorized these predicates, not the transaction's sender. Recover the sender
    /// from the envelope and require it to match before trusting the wire claim. This costs one
    /// extra ECDSA recovery on transactions that carry predicates, and nothing on the
    /// predicate-free path.
    ///
    /// Rejections carry a stable low-cardinality reason via
    /// [`ValidityAuthorizationError::as_label`].
    pub fn validate_forwarded(
        tx: &BasePooledTransaction,
        mode: ValiditySignatureMode,
    ) -> Result<(), ValidityAuthorizationError> {
        mode.check(!tx.validity_conditions().is_empty(), tx.validity_signature().as_ref())?;
        // `off` accepts unsigned sidecars, so it enforces nothing: return before paying for an
        // envelope recovery and digest no rejection can follow from.
        if mode == ValiditySignatureMode::Off {
            return Ok(());
        }
        let Some(signature) = tx.validity_signature() else {
            return Ok(());
        };
        let predicates: Vec<_> = tx.validity_conditions().submitted().cloned().collect();
        // The signature must belong to the key that signed the envelope, not to the
        // sender the forwarder claims.
        let envelope_sender = tx
            .consensus_ref()
            .inner()
            .recover_signer()
            .map_err(|_| ValidityAuthorizationError::InvalidSignature)?;
        if envelope_sender != tx.sender() {
            return Err(ValidityAuthorizationError::InvalidSignature);
        }
        Self::verify(tx, &predicates, Some(&signature), mode)
    }

    /// Checks that `signature` authorizes `predicates` for `tx`'s sender.
    ///
    /// The digest binds the transaction's chain ID and complete signed transaction hash, so a
    /// sidecar cannot be moved to another transaction or chain, and every predicate field, so
    /// the authorized set cannot be edited. `tx.sender()` must already be the envelope sender.
    fn verify(
        tx: &BasePooledTransaction,
        predicates: &[ValidityPredicate],
        signature: Option<&Signature>,
        mode: ValiditySignatureMode,
    ) -> Result<(), ValidityAuthorizationError> {
        if mode == ValiditySignatureMode::Off {
            return Ok(());
        }
        let Some(signature) = signature else {
            return Ok(());
        };
        let chain_id = tx.chain_id().ok_or(ValidityAuthorizationError::MissingChainId)?;
        if signature.normalize_s().is_some() {
            return Err(ValidityAuthorizationError::InvalidSignature);
        }
        let digest = Self::signing_hash(chain_id, *tx.hash(), predicates);
        let signer = signature
            .recover_address_from_prehash(&digest)
            .map_err(|_| ValidityAuthorizationError::InvalidSignature)?;
        if signer != tx.sender() {
            return Err(ValidityAuthorizationError::InvalidSignature);
        }
        Ok(())
    }

    /// Returns the EIP-712 digest a sender must sign to authorize these predicates.
    ///
    /// The domain is `Base Transaction Validity`, version `1`, with the transaction's
    /// chain ID. The message binds the complete signed transaction hash and all
    /// predicate fields. Sorting by EIP-712 struct hash makes conjunction order
    /// irrelevant, while retaining duplicates and normalizing omitted storage masks.
    pub fn signing_hash(
        chain_id: u64,
        transaction_hash: B256,
        predicates: &[ValidityPredicate],
    ) -> B256 {
        let message = Eip712ValidityAuthorization {
            transactionHash: transaction_hash,
            validity: Self::canonical_predicates(predicates),
        };
        message.eip712_signing_hash(&eip712_domain! {
            name: "Base Transaction Validity",
            version: "1",
            chain_id: chain_id,
        })
    }

    /// Returns wallet-facing predicates sorted by their EIP-712 struct hashes.
    /// Evaluation ordering remains independent; duplicate predicates are retained.
    pub fn canonical_predicates(predicates: &[ValidityPredicate]) -> Vec<Eip712ValidityPredicate> {
        let mut data: Vec<_> = predicates.iter().map(Self::predicate_data).collect();
        data.sort_by_cached_key(SolStruct::eip712_hash_struct);
        data
    }

    /// Converts a predicate to its canonical EIP-712 representation.
    pub const fn predicate_data(predicate: &ValidityPredicate) -> Eip712ValidityPredicate {
        let (account, slot, mask, op, value) = match predicate {
            ValidityPredicate::Balance { address, op, value }
            | ValidityPredicate::Nonce { address, op, value } => {
                (*address, U256::ZERO, U256::ZERO, *op, *value)
            }
            ValidityPredicate::Storage { address, slot, mask, op, value } => {
                (*address, *slot, *mask, *op, *value)
            }
            ValidityPredicate::BlockNumber { op, value }
            | ValidityPredicate::FlashblockIndex { op, value } => {
                (Address::ZERO, U256::ZERO, U256::ZERO, *op, *value)
            }
        };
        Eip712ValidityPredicate {
            kind: predicate.kind() as u8,
            operator: op as u8,
            account,
            slot,
            mask,
            value,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxEip1559, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Signature, TxKind};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_consensus::{BaseTransactionSigned, BaseTypedTransaction, TxDeposit};
    use reth_transaction_pool::{
        TransactionOrigin, ValidPoolTransaction, identifier::TransactionId,
    };

    use super::*;
    use crate::{
        TransactionValidity, ValidatedTransaction, ValidatedTransactionExtensions,
        ValidityOperator, ValidityPredicateKind,
    };

    fn verify(
        tx: &BasePooledTransaction,
        predicates: &[ValidityPredicate],
        signature: Option<&Signature>,
    ) -> Result<(), ValidityAuthorizationError> {
        ValidityAuthorization::validate_recovered(
            tx,
            TransactionValidity {
                validity: predicates.to_vec(),
                validity_signature: signature.copied(),
            },
            ValiditySignatureMode::Required,
        )
        .map(|_| ())
    }

    fn transaction(signer: &PrivateKeySigner, chain_id: u64, nonce: u64) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0x11)),
            ..Default::default()
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let signed =
            BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Eip1559(tx), signature);
        BasePooledTransaction::recover_raw_transaction(&signed.encoded_2718()).unwrap()
    }

    fn predicates() -> Vec<ValidityPredicate> {
        vec![
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x22),
                op: ValidityOperator::GreaterThan,
                value: U256::from(10),
            },
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0x33),
                slot: U256::from(7),
                mask: U256::from(255),
                op: ValidityOperator::Equal,
                value: U256::from(1),
            },
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            },
            ValidityPredicate::FlashblockIndex {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(3),
            },
        ]
    }

    fn sign(
        signer: &PrivateKeySigner,
        tx: &BasePooledTransaction,
        predicates: &[ValidityPredicate],
    ) -> Signature {
        signer
            .sign_hash_sync(&ValidityAuthorization::signing_hash(
                tx.chain_id().unwrap(),
                *tx.hash(),
                predicates,
            ))
            .unwrap()
    }

    #[test]
    fn eip712_digest_matches_independently_encoded_vector() {
        // Independently encoded with Keccak-256 and the documented EIP-712 types:
        // chain 8453, hash 0x44...44, balance/storage/block/flashblock predicates in canonical order.
        let expected: B256 =
            "0xccc8fc76b39e370a65b7e6c377ad2f7a00d309b80f5e100cf119b03f41de294d".parse().unwrap();
        assert_eq!(
            ValidityAuthorization::signing_hash(8453, B256::repeat_byte(0x44), &predicates()),
            expected,
        );
    }

    #[test]
    fn nonce_digest_matches_independently_encoded_vector() {
        let predicate = ValidityPredicate::Nonce {
            address: Address::repeat_byte(0x44),
            op: ValidityOperator::Equal,
            value: U256::from(7),
        };
        // Independent Keccak-256 encoding: nonce kind 4, operator 2, zero slot/mask.
        let expected: B256 =
            "0x021385c3ddaed95323b4f834b255046fb76b8a315ea935efaec986ae00d2ffec".parse().unwrap();
        assert_eq!(
            ValidityAuthorization::signing_hash(8453, B256::repeat_byte(0x44), &[predicate]),
            expected,
        );
    }

    #[test]
    fn omitted_storage_mask_signs_the_same_as_explicit_full_mask() {
        let omitted: ValidityPredicate = serde_json::from_str(
            r#"{"type":"storage","params":{"address":"0x3333333333333333333333333333333333333333","slot":"0x7","op":"=","value":"0x1"}}"#,
        ).unwrap();
        let explicit = ValidityPredicate::Storage {
            address: Address::repeat_byte(0x33),
            slot: U256::from(7),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(1),
        };
        assert_eq!(
            ValidityAuthorization::signing_hash(8453, B256::repeat_byte(0x44), &[omitted]),
            ValidityAuthorization::signing_hash(8453, B256::repeat_byte(0x44), &[explicit]),
        );
    }

    #[test]
    fn unprotected_legacy_transactions_cannot_authorize_predicates() {
        let signer = PrivateKeySigner::random();
        let legacy = TxLegacy { chain_id: None, gas_limit: 21_000, ..Default::default() };
        let signature = signer.sign_hash_sync(&legacy.signature_hash()).unwrap();
        let signed =
            BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Legacy(legacy), signature);
        let tx = BasePooledTransaction::recover_raw_transaction(&signed.encoded_2718()).unwrap();
        assert_eq!(
            verify(&tx, &predicates(), Some(&signature)),
            Err(ValidityAuthorizationError::MissingChainId),
        );
        assert!(
            ValidityAuthorization::validate_recovered(
                &tx,
                TransactionValidity { validity: predicates(), validity_signature: Some(signature) },
                ValiditySignatureMode::Off,
            )
            .is_ok()
        );
    }

    #[test]
    fn user_authorization_survives_sorting_and_builder_wire_forwarding() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let mut validity = predicates();
        // Builder ingress rejects the trailing flashblock-index predicate.
        validity.pop();
        validity.push(ValidityPredicate::Nonce {
            address: Address::repeat_byte(0x44),
            op: ValidityOperator::Equal,
            value: U256::from(7),
        });
        let signature = sign(&signer, &tx, &validity);
        assert_eq!(verify(&tx, &validity, Some(&signature)), Ok(()));
        let validity = ValidityAuthorization::validate_recovered(
            &tx,
            TransactionValidity { validity, validity_signature: Some(signature) },
            ValiditySignatureMode::Required,
        )
        .unwrap();
        let tx = tx.with_validity(validity);
        let pooled = ValidPoolTransaction {
            transaction: tx,
            transaction_id: TransactionId::new(0.into(), 0),
            propagate: false,
            timestamp: std::time::Instant::now(),
            origin: TransactionOrigin::Private,
            authority_ids: None,
        };
        let wire = ValidatedTransaction {
            sender: pooled.transaction.sender(),
            raw: pooled.transaction.encoded_2718().clone(),
            metering: None,
            extensions: TransactionValidity::extract(&pooled),
        };
        let decoded: ValidatedTransaction<TransactionValidity> =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        let inbound = BasePooledTransaction::recover_raw_transaction(&decoded.raw).unwrap();
        let inbound = decoded.extensions.apply(inbound).unwrap();
        assert_eq!(inbound.validity_signature(), Some(signature));
        assert_eq!(
            verify(
                &inbound,
                &inbound.validity_predicates().cloned().collect::<Vec<_>>(),
                inbound.validity_signature().as_ref(),
            ),
            Ok(())
        );
        // Replacing predicates through the unsigned API must not retain stale authorization.
        let unsigned = inbound.with_validity_predicates(predicates());
        assert_eq!(unsigned.validity_signature(), None);
        assert_eq!(
            verify(
                &unsigned,
                &unsigned.validity_predicates().cloned().collect::<Vec<_>>(),
                unsigned.validity_signature().as_ref(),
            ),
            Err(ValidityAuthorizationError::MissingSignature)
        );
    }

    #[test]
    fn rejects_missing_wrong_sender_and_noncanonical_signatures() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let predicates = predicates();
        assert_eq!(
            verify(&tx, &predicates, None),
            Err(ValidityAuthorizationError::MissingSignature)
        );
        let wrong_signature = sign(&PrivateKeySigner::random(), &tx, &predicates);
        assert_eq!(
            verify(&tx, &predicates, Some(&wrong_signature)),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
        let signature = sign(&signer, &tx, &predicates);
        let curve_order: U256 =
            "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141".parse().unwrap();
        let high_s = Signature::new(signature.r(), curve_order - signature.s(), !signature.v());
        assert_eq!(
            verify(&tx, &predicates, Some(&high_s)),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
        let malformed = Signature::new(U256::ZERO, U256::ZERO, false);
        assert_eq!(
            verify(&tx, &predicates, Some(&malformed)),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_predicate_addition_removal_and_every_field_mutation() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let mut predicates = predicates();
        predicates.push(ValidityPredicate::Nonce {
            address: Address::repeat_byte(0x44),
            op: ValidityOperator::Equal,
            value: U256::from(7),
        });
        let signature = sign(&signer, &tx, &predicates);
        assert_eq!(verify(&tx, &predicates, Some(&signature)), Ok(()));
        let mut mutations = Vec::new();
        let mut added = predicates.clone();
        added.push(predicates[0].clone());
        mutations.push(added);
        let mut removed = predicates.clone();
        removed.remove(0);
        mutations.push(removed);
        for index in 0..predicates.len() {
            let mut changed = predicates.clone();
            match &mut changed[index] {
                ValidityPredicate::Balance { value, .. }
                | ValidityPredicate::Nonce { value, .. }
                | ValidityPredicate::Storage { value, .. }
                | ValidityPredicate::BlockNumber { value, .. }
                | ValidityPredicate::FlashblockIndex { value, .. } => *value += U256::from(1),
            }
            mutations.push(changed);
            let mut changed = predicates.clone();
            match &mut changed[index] {
                ValidityPredicate::Balance { op, .. }
                | ValidityPredicate::Nonce { op, .. }
                | ValidityPredicate::Storage { op, .. }
                | ValidityPredicate::BlockNumber { op, .. }
                | ValidityPredicate::FlashblockIndex { op, .. } => *op = ValidityOperator::NotEqual,
            }
            mutations.push(changed);
        }
        for index in [0, 1, 4] {
            let mut changed = predicates.clone();
            match &mut changed[index] {
                ValidityPredicate::Balance { address, .. }
                | ValidityPredicate::Nonce { address, .. }
                | ValidityPredicate::Storage { address, .. } => *address = Address::ZERO,
                _ => unreachable!(),
            }
            mutations.push(changed);
        }
        let mut slot = predicates.clone();
        if let ValidityPredicate::Storage { slot, .. } = &mut slot[1] {
            *slot += U256::from(1);
        }
        mutations.push(slot);
        let mut mask = predicates.clone();
        if let ValidityPredicate::Storage { mask, .. } = &mut mask[1] {
            *mask = U256::MAX;
        }
        mutations.push(mask);
        let mut kind = predicates;
        kind[2] = ValidityPredicate::FlashblockIndex {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(100),
        };
        mutations.push(kind);

        for changed in mutations {
            assert_eq!(
                verify(&tx, &changed, Some(&signature)),
                Err(ValidityAuthorizationError::InvalidSignature)
            );
        }
    }

    #[test]
    fn rejects_cross_transaction_and_cross_chain_replay() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let predicates = predicates();
        let signature = sign(&signer, &tx, &predicates);
        for other in [transaction(&signer, 8453, 1), transaction(&signer, 84532, 0)] {
            assert_eq!(
                verify(&other, &predicates, Some(&signature)),
                Err(ValidityAuthorizationError::InvalidSignature)
            );
        }
        let wrong_domain = signer
            .sign_hash_sync(&ValidityAuthorization::signing_hash(84532, *tx.hash(), &predicates))
            .unwrap();
        assert_eq!(
            verify(&tx, &predicates, Some(&wrong_domain)),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
    }

    #[rstest::rstest]
    #[case::legacy_unsigned(ValiditySignatureMode::Off, false, Ok(()))]
    #[case::legacy_signed(ValiditySignatureMode::Off, true, Ok(()))]
    #[case::optional_unsigned(ValiditySignatureMode::VerifyIfPresent, false, Ok(()))]
    #[case::optional_signed(ValiditySignatureMode::VerifyIfPresent, true, Ok(()))]
    #[case::required_unsigned(
        ValiditySignatureMode::Required,
        false,
        Err(ValidityAuthorizationError::MissingSignature)
    )]
    #[case::required_signed(ValiditySignatureMode::Required, true, Ok(()))]
    fn staged_policy_authorizes_sidecars(
        #[case] mode: ValiditySignatureMode,
        #[case] signed: bool,
        #[case] expected: Result<(), ValidityAuthorizationError>,
    ) {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let predicates = predicates();
        let signature = signed.then(|| sign(&signer, &tx, &predicates));
        let result = ValidityAuthorization::validate_recovered(
            &tx,
            TransactionValidity { validity: predicates, validity_signature: signature },
            mode,
        )
        .map(|_| ());
        assert_eq!(result, expected);
    }

    #[test]
    fn off_preserves_unverified_signatures_at_raw_ingress() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let predicates = predicates();
        let signature = sign(&signer, &tx, &predicates);
        let curve_order: U256 =
            "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141".parse().unwrap();
        let signatures = [
            sign(&PrivateKeySigner::random(), &tx, &predicates),
            Signature::new(U256::ZERO, U256::ZERO, false),
            Signature::new(signature.r(), curve_order - signature.s(), !signature.v()),
        ];
        for signature in signatures {
            let sidecar = TransactionValidity {
                validity: predicates.clone(),
                validity_signature: Some(signature),
            };
            let validity =
                ValidityAuthorization::validate_recovered(&tx, sidecar, ValiditySignatureMode::Off)
                    .unwrap();
            let attached = tx.clone().with_validity(validity);
            assert_eq!(attached.validity_signature(), Some(signature));
            assert_eq!(attached.validity_predicates().count(), predicates.len());
        }
    }

    #[rstest::rstest]
    #[case::optional(ValiditySignatureMode::VerifyIfPresent)]
    #[case::required(ValiditySignatureMode::Required)]
    fn optional_verification_never_accepts_a_bad_signature(#[case] mode: ValiditySignatureMode) {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let predicates = predicates();
        let signature = sign(&PrivateKeySigner::random(), &tx, &predicates);
        assert_eq!(
            ValidityAuthorization::validate_recovered(
                &tx,
                TransactionValidity { validity: predicates, validity_signature: Some(signature) },
                mode
            )
            .map(|_| ()),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
    }

    #[test]
    fn signing_is_permutation_independent_but_keeps_duplicate_multiplicity() {
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        let mut predicates = predicates();
        let signature = sign(&signer, &tx, &predicates);
        predicates.reverse();
        assert_eq!(verify(&tx, &predicates, Some(&signature)), Ok(()));
        predicates.rotate_left(1);
        assert_eq!(verify(&tx, &predicates, Some(&signature)), Ok(()));
        predicates.push(predicates[0].clone());
        assert_eq!(
            verify(&tx, &predicates, Some(&signature)),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
    }

    #[test]
    fn wire_discriminants_are_pinned_by_the_wallet_contract() {
        assert_eq!(
            [
                ValidityPredicateKind::Balance as u8,
                ValidityPredicateKind::Storage as u8,
                ValidityPredicateKind::BlockNumber as u8,
                ValidityPredicateKind::FlashblockIndex as u8,
                ValidityPredicateKind::Nonce as u8,
            ],
            [0, 1, 2, 3, 4]
        );
        assert_eq!(
            [
                ValidityOperator::LessThan as u8,
                ValidityOperator::LessThanOrEqual as u8,
                ValidityOperator::Equal as u8,
                ValidityOperator::NotEqual as u8,
                ValidityOperator::GreaterThan as u8,
                ValidityOperator::GreaterThanOrEqual as u8,
            ],
            [0, 1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn rejects_predicates_for_transactions_without_a_chain_domain() {
        let deposit: BaseTransactionSigned = TxDeposit::default().into();
        let tx = BasePooledTransaction::new(
            alloy_consensus::transaction::Recovered::new_unchecked(deposit, Address::ZERO),
            0,
        );
        let signature = Signature::new(U256::from(1), U256::from(1), false);
        assert_eq!(
            verify(&tx, &predicates(), Some(&signature)),
            Err(ValidityAuthorizationError::MissingChainId)
        );
    }

    #[test]
    fn forwarded_validation_rejects_a_wire_sender_the_envelope_did_not_sign() {
        // A forwarder may send any `sender` field alongside a validly signed envelope. The
        // sidecar signature is checked against the envelope's own sender, so a wire sender
        // that disagrees is rejected even though the envelope itself is valid.
        let envelope_signer = PrivateKeySigner::random();
        let tx = transaction(&envelope_signer, 8453, 0);
        let predicates = predicates();
        let signature = sign(&envelope_signer, &tx, &predicates);
        let configured = tx.clone().with_validity(TransactionValidity {
            validity: predicates.clone(),
            validity_signature: Some(signature),
        });
        assert_eq!(
            ValidityAuthorization::validate_forwarded(&configured, ValiditySignatureMode::Required),
            Ok(())
        );
        // The same authorized payload, re-labeled with another account as the sender. The
        // builder rebuilds a pooled transaction from the forwarded sender exactly this way,
        // so this is the shape a lying forwarder actually produces.
        let forged = BasePooledTransaction::decode_2718_with_sender(
            tx.encoded_2718().clone(),
            PrivateKeySigner::random().address(),
        )
        .unwrap()
        .with_validity(TransactionValidity {
            validity: predicates,
            validity_signature: Some(signature),
        });
        assert_eq!(
            ValidityAuthorization::validate_forwarded(&forged, ValiditySignatureMode::Required),
            Err(ValidityAuthorizationError::InvalidSignature)
        );
    }

    #[test]
    fn forwarded_validation_does_not_recover_signers_for_unpredicated_traffic() {
        // Predicate-free transactions are the common case and must not pay an ECDSA
        // recovery or any hashing on the builder insert path.
        let signer = PrivateKeySigner::random();
        let tx = transaction(&signer, 8453, 0);
        assert!(tx.validity_conditions().is_empty());
        for mode in [
            ValiditySignatureMode::Off,
            ValiditySignatureMode::VerifyIfPresent,
            ValiditySignatureMode::Required,
        ] {
            assert_eq!(ValidityAuthorization::validate_forwarded(&tx, mode), Ok(()));
        }
    }
}
