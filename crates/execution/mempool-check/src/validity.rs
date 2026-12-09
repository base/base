//! Validity predicates: conditions a sender attaches to a transaction, as submitted and signed,
//! and the conditions the pool reads from them.

use core::{fmt, str::FromStr};

use alloy_primitives::{Address, B256, Signature, U256};
use alloy_sol_types::{SolStruct, eip712_domain, sol};
use base_mempool::{Cond, Field, Op, StorageSlot, Subject};

use crate::{CheckError, Invalid, Retryable};

sol! {
    /// One predicate as the sender signs it (EIP-712); unused fields are zero.
    #[derive(Debug)]
    struct ValidityPredicate {
        uint8 kind;
        uint8 operator;
        address account;
        uint256 slot;
        uint256 mask;
        uint256 value;
    }

    /// What the sender signs to bind predicates to one signed transaction (EIP-712).
    #[derive(Debug)]
    struct ValidityAuthorization {
        bytes32 transactionHash;
        ValidityPredicate[] validity;
    }
}

/// A predicate as submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Predicate {
    /// `balance(address) op value`.
    Balance {
        /// Account read.
        address: Address,
        /// Comparison.
        op: Op,
        /// Right-hand side.
        value: U256,
    },
    /// `nonce(address) op value`, on the account nonce.
    Nonce {
        /// Account read.
        address: Address,
        /// Comparison.
        op: Op,
        /// Right-hand side.
        value: U256,
    },
    /// `storage(address, slot) & mask op value`, with `value` inside `mask`.
    Storage {
        /// Contract read.
        address: Address,
        /// Slot read.
        slot: U256,
        /// Bits compared, in place.
        mask: U256,
        /// Comparison.
        op: Op,
        /// Right-hand side, in place.
        value: U256,
    },
    /// `block.number op value`, on the block that includes the transaction.
    BlockNumber {
        /// Comparison.
        op: Op,
        /// Right-hand side.
        value: U256,
    },
    /// A flashblock-index comparison. Still decoded so that signed submissions get a precise
    /// refusal, but no block satisfies it: Base no longer builds flashblocks.
    FlashblockIndex {
        /// Comparison.
        op: Op,
        /// Right-hand side.
        value: U256,
    },
}

/// Why submitted predicates are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ValidityError {
    /// More than [`Validity::MAX_PREDICATES`] predicates.
    #[error("more than {} validity predicates", Validity::MAX_PREDICATES)]
    TooMany,
    /// A storage mask that is empty or not one run of bits.
    #[error("storage predicate {index} does not mask one run of bits")]
    SplitMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A storage value with bits outside its mask: it can never match.
    #[error("storage predicate {index} has value bits outside its mask")]
    ValueOutsideMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A flashblock-index predicate.
    #[error("flashblock-index predicate {index} is not supported")]
    FlashblockIndex {
        /// Position of the predicate.
        index: usize,
    },
    /// The policy requires a signature and there is none.
    #[error("validity predicates require a sender signature")]
    MissingSignature,
    /// A signature without predicates.
    #[error("validity signature without predicates")]
    UnexpectedSignature,
    /// Signed predicates on a transaction that commits to no chain.
    #[error("signed validity predicates require a chain-protected transaction")]
    MissingChainId,
    /// A signature that is malleable or not from the sender.
    #[error("validity signature not from the sender")]
    InvalidSignature,
    /// Predicates without a block-number upper bound: the transaction would never expire.
    #[error("validity predicates require a block-number upper bound")]
    MissingExpiry,
    /// The tightest block-number upper bound is before the block being built.
    #[error("block-number predicate {index} has already passed")]
    Expired {
        /// Position of the predicate.
        index: usize,
    },
}

/// How the sender's signature over its predicates is enforced while wallets adopt it, on the
/// ingress and the builders alike.
///
/// Deploy `VerifyIfPresent` fleet-wide before migrating clients, then switch to `Required`.
/// Optional verification does not prevent signature-stripping attacks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValiditySignatureMode {
    /// Signatures are ignored.
    #[default]
    Off,
    /// A signature is verified when present.
    VerifyIfPresent,
    /// Every set of predicates must be signed.
    Required,
}

impl fmt::Display for ValiditySignatureMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Off => "off",
            Self::VerifyIfPresent => "verify-if-present",
            Self::Required => "required",
        })
    }
}

impl FromStr for ValiditySignatureMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "verify-if-present" => Ok(Self::VerifyIfPresent),
            "required" => Ok(Self::Required),
            _ => Err("expected off, verify-if-present, or required"),
        }
    }
}

/// The predicates submitted with a transaction, and the sender's signature over them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validity {
    /// The predicates; all must hold at inclusion.
    pub predicates: Vec<Predicate>,
    /// The sender's EIP-712 signature over the predicates and the transaction hash.
    pub signature: Option<Signature>,
}

impl Predicate {
    /// The kind number of the signed form.
    pub const fn kind(&self) -> u8 {
        match self {
            Self::Balance { .. } => 0,
            Self::Storage { .. } => 1,
            Self::BlockNumber { .. } => 2,
            Self::FlashblockIndex { .. } => 3,
            Self::Nonce { .. } => 4,
        }
    }

    /// The operator number of the signed form.
    pub const fn operator(op: Op) -> u8 {
        match op {
            Op::Lt => 0,
            Op::Le => 1,
            Op::Eq => 2,
            Op::Ne => 3,
            Op::Gt => 4,
            Op::Ge => 5,
        }
    }

    /// The signed form.
    pub const fn signed(&self) -> ValidityPredicate {
        let (account, slot, mask, op, value) = match *self {
            Self::Balance { address, op, value } | Self::Nonce { address, op, value } => {
                (address, U256::ZERO, U256::ZERO, op, value)
            }
            Self::Storage { address, slot, mask, op, value } => (address, slot, mask, op, value),
            Self::BlockNumber { op, value } | Self::FlashblockIndex { op, value } => {
                (Address::ZERO, U256::ZERO, U256::ZERO, op, value)
            }
        };
        ValidityPredicate {
            kind: self.kind(),
            operator: Self::operator(op),
            account,
            slot,
            mask,
            value,
        }
    }

    /// The condition the pool reads. `index` is the predicate's position, for errors.
    ///
    /// A storage mask must be one run of bits: the pool indexes conditions by field, and a
    /// slot can then carry only a few distinct fields.
    pub fn cond(&self, index: usize) -> Result<Cond, ValidityError> {
        Ok(match *self {
            Self::Balance { address, op, value } => {
                Cond { subject: Subject::Balance(address), op, value }
            }
            Self::Nonce { address, op, value } => {
                Cond { subject: Subject::Nonce(address), op, value }
            }
            Self::BlockNumber { op, value } => Cond { subject: Subject::Number, op, value },
            Self::Storage { address, slot, mask, op, value } => {
                let field = Field::from_mask(mask).ok_or(ValidityError::SplitMask { index })?;
                if !(value & !mask).is_zero() {
                    return Err(ValidityError::ValueOutsideMask { index });
                }
                let subject = Subject::Storage(StorageSlot { address, slot }, field);
                Cond { subject, op, value: field.read(value) }
            }
            Self::FlashblockIndex { .. } => return Err(ValidityError::FlashblockIndex { index }),
        })
    }
}

impl Validity {
    /// Most predicates one transaction may carry.
    pub const MAX_PREDICATES: usize = 64;

    /// Longest a transaction with predicates may wait for inclusion, in seconds.
    pub const MAX_EXPIRY_SECS: u64 = 60;

    /// Checks that predicates expire: one of them bounds the block number from above (`<`, `<=`
    /// or `=`), and the tightest such bound is neither before `next_block`, the block being
    /// built, nor more than [`Self::MAX_EXPIRY_SECS`] of blocks at `block_interval_ms` after it.
    /// A transaction without predicates passes.
    ///
    /// A missing or passed bound is [`Invalid`]; a bound too far ahead is [`Retryable`], since a
    /// later head brings it within reach.
    pub fn check_expiry(&self, next_block: u64, block_interval_ms: u64) -> Result<(), CheckError> {
        if self.predicates.is_empty() {
            return Ok(());
        }
        let (index, last) = self
            .predicates
            .iter()
            .enumerate()
            .filter_map(|(index, predicate)| match *predicate {
                Predicate::BlockNumber { op: Op::Lt, value } => {
                    Some((index, value.saturating_sub(U256::from(1))))
                }
                Predicate::BlockNumber { op: Op::Le | Op::Eq, value } => Some((index, value)),
                _ => None,
            })
            .min_by_key(|&(_, last)| last)
            .ok_or(Invalid::Validity(ValidityError::MissingExpiry))?;
        if last < U256::from(next_block) {
            return Err(Invalid::Validity(ValidityError::Expired { index }).into());
        }
        let blocks = (Self::MAX_EXPIRY_SECS * 1_000).div_ceil(block_interval_ms);
        if last > U256::from(next_block.saturating_add(blocks)) {
            return Err(Retryable::ValidityExpiryTooFar { index }.into());
        }
        Ok(())
    }

    /// The conditions the pool reads, one per predicate.
    pub fn conds(&self) -> Result<Vec<Cond>, ValidityError> {
        if self.predicates.len() > Self::MAX_PREDICATES {
            return Err(ValidityError::TooMany);
        }
        self.predicates.iter().enumerate().map(|(index, pred)| pred.cond(index)).collect()
    }

    /// Checks the signature against `mode`: that `sender` signed the predicates for the
    /// transaction `tx_hash` on chain `chain_id`, with a low-`s` signature.
    ///
    /// A `trusted` submission, forwarded by a node that already verified it, is held to the
    /// mode's shape rules only.
    pub fn authorize(
        &self,
        mode: ValiditySignatureMode,
        chain_id: Option<u64>,
        tx_hash: B256,
        sender: Address,
        trusted: bool,
    ) -> Result<(), ValidityError> {
        let has_predicates = !self.predicates.is_empty();
        let signature = match (mode, has_predicates, &self.signature) {
            (ValiditySignatureMode::Off, ..)
            | (_, false, None)
            | (ValiditySignatureMode::VerifyIfPresent, true, None) => return Ok(()),
            (_, false, Some(_)) => return Err(ValidityError::UnexpectedSignature),
            (ValiditySignatureMode::Required, true, None) => {
                return Err(ValidityError::MissingSignature);
            }
            (_, true, Some(signature)) => signature,
        };
        if trusted {
            return Ok(());
        }
        let chain_id = chain_id.ok_or(ValidityError::MissingChainId)?;
        if signature.normalize_s().is_some() {
            return Err(ValidityError::InvalidSignature);
        }
        let digest = Self::signing_hash(chain_id, tx_hash, &self.predicates);
        match signature.recover_address_from_prehash(&digest) {
            Ok(signer) if signer == sender => Ok(()),
            _ => Err(ValidityError::InvalidSignature),
        }
    }

    /// The EIP-712 hash a sender signs to bind `predicates` to the transaction `tx_hash` on
    /// chain `chain_id`. The predicates are signed as a set, sorted by struct hash, duplicates
    /// kept.
    pub fn signing_hash(chain_id: u64, tx_hash: B256, predicates: &[Predicate]) -> B256 {
        let mut validity: Vec<ValidityPredicate> =
            predicates.iter().map(Predicate::signed).collect();
        validity.sort_by_cached_key(SolStruct::eip712_hash_struct);
        let message = ValidityAuthorization { transactionHash: tx_hash, validity };
        message.eip712_signing_hash(&eip712_domain! {
            name: "Base Transaction Validity",
            version: "1",
            chain_id: chain_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_mempool::Test;

    use super::*;
    use crate::Head;

    const HASH: B256 = B256::repeat_byte(0x44);

    fn predicates() -> Vec<Predicate> {
        vec![
            Predicate::Balance {
                address: Address::repeat_byte(0x22),
                op: Op::Gt,
                value: U256::from(10),
            },
            Predicate::Storage {
                address: Address::repeat_byte(0x33),
                slot: U256::from(7),
                mask: U256::from(255),
                op: Op::Eq,
                value: U256::from(1),
            },
            Predicate::BlockNumber { op: Op::Le, value: U256::from(100) },
            Predicate::FlashblockIndex { op: Op::Le, value: U256::from(3) },
        ]
    }

    /// The digests wallets sign today: independently encoded vectors, so signed submissions
    /// keep verifying.
    #[test]
    fn signing_hash_matches_the_wallet_vectors() {
        let expected: B256 =
            "0xccc8fc76b39e370a65b7e6c377ad2f7a00d309b80f5e100cf119b03f41de294d".parse().unwrap();
        assert_eq!(Validity::signing_hash(8453, HASH, &predicates()), expected);
        let nonce = Predicate::Nonce {
            address: Address::repeat_byte(0x44),
            op: Op::Eq,
            value: U256::from(7),
        };
        let expected: B256 =
            "0x021385c3ddaed95323b4f834b255046fb76b8a315ea935efaec986ae00d2ffec".parse().unwrap();
        assert_eq!(Validity::signing_hash(8453, HASH, &[nonce]), expected);
        let mut reversed = predicates();
        reversed.reverse();
        assert_eq!(
            Validity::signing_hash(8453, HASH, &reversed),
            Validity::signing_hash(8453, HASH, &predicates()),
            "predicates are signed as a set"
        );
    }

    #[test]
    fn predicates_become_the_conditions_the_pool_reads() {
        let slot = StorageSlot { address: Address::repeat_byte(0x33), slot: U256::from(7) };
        let storage = Predicate::Storage {
            address: slot.address,
            slot: slot.slot,
            mask: U256::from(0xff00),
            op: Op::Ge,
            value: U256::from(0x0300),
        };
        let cond = storage.cond(0).unwrap();
        assert_eq!(cond.subject, Subject::Storage(slot, Field::new(8, 8).unwrap()));
        assert_eq!(cond.value, U256::from(3), "compared in the field's units");
        let preds: Vec<_> = cond.predicates().unwrap().collect();
        assert_eq!(preds[0].test, Test::NotBelow(U256::from(3)));

        let nonce = Predicate::Nonce { address: Address::ZERO, op: Op::Lt, value: U256::from(2) };
        assert_eq!(nonce.cond(0).unwrap().subject, Subject::Nonce(Address::ZERO));
        let number = Predicate::BlockNumber { op: Op::Eq, value: U256::from(5) };
        assert_eq!(number.cond(0).unwrap().subject, Subject::Number);
    }

    #[test]
    fn malformed_predicates_are_refused_with_their_position() {
        let storage = |mask: u64, value: u64| Predicate::Storage {
            address: Address::ZERO,
            slot: U256::ZERO,
            mask: U256::from(mask),
            op: Op::Eq,
            value: U256::from(value),
        };
        let refused = |predicates: Vec<Predicate>| Validity { predicates, signature: None }.conds();
        let ok = storage(0xff, 1);
        assert_eq!(
            refused(vec![ok, storage(0xf0f0, 0)]),
            Err(ValidityError::SplitMask { index: 1 })
        );
        assert_eq!(refused(vec![storage(0, 0)]), Err(ValidityError::SplitMask { index: 0 }));
        assert_eq!(
            refused(vec![ok, storage(0xff, 0x100)]),
            Err(ValidityError::ValueOutsideMask { index: 1 })
        );
        let flashblock = Predicate::FlashblockIndex { op: Op::Eq, value: U256::ZERO };
        assert_eq!(refused(vec![flashblock]), Err(ValidityError::FlashblockIndex { index: 0 }));
        assert_eq!(refused(vec![ok; Validity::MAX_PREDICATES]).map(|conds| conds.len()), Ok(64));
        assert_eq!(refused(vec![ok; Validity::MAX_PREDICATES + 1]), Err(ValidityError::TooMany));
    }

    /// At 2-second blocks the 60-second window spans 30 blocks: building block 100, bounds 100
    /// to 130 pass.
    #[test]
    fn predicates_must_expire_within_the_window() {
        let expiry = |predicates: Vec<Predicate>| {
            Validity { predicates, signature: None }
                .check_expiry(100, Head::LEGACY_BLOCK_INTERVAL_MS)
                .map_err(|error| error.to_string())
        };
        let number = |op, value: u64| Predicate::BlockNumber { op, value: U256::from(value) };
        let balance =
            Predicate::Balance { address: Address::ZERO, op: Op::Ge, value: U256::from(1) };
        let missing = Invalid::Validity(ValidityError::MissingExpiry).to_string();

        assert_eq!(expiry(Vec::new()), Ok(()), "a plain transaction needs no expiry");
        assert_eq!(expiry(vec![balance]), Err(missing.clone()));
        assert_eq!(
            expiry(vec![balance, number(Op::Ge, 0), number(Op::Ne, 0)]),
            Err(missing),
            "lower bounds and inequalities never expire"
        );
        for (op, value) in [(Op::Eq, 100), (Op::Le, 100), (Op::Lt, 101), (Op::Le, 130)] {
            assert_eq!(expiry(vec![balance, number(op, value)]), Ok(()), "{op:?} {value}");
        }
        for (op, value) in [(Op::Lt, 100), (Op::Le, 99), (Op::Lt, 0)] {
            assert_eq!(
                expiry(vec![balance, number(op, value)]),
                Err(Invalid::Validity(ValidityError::Expired { index: 1 }).to_string()),
                "{op:?} {value}"
            );
        }
        assert_eq!(
            expiry(vec![balance, number(Op::Le, 131)]),
            Err(Retryable::ValidityExpiryTooFar { index: 1 }.to_string())
        );
        assert_eq!(
            expiry(vec![number(Op::Le, 150), number(Op::Le, 140)]),
            Err(Retryable::ValidityExpiryTooFar { index: 1 }.to_string()),
            "the tightest bound decides"
        );
        assert_eq!(expiry(vec![number(Op::Le, 150), number(Op::Le, 130)]), Ok(()));
    }

    #[test]
    fn signature_modes_enforce_the_sender_signature() {
        let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(9)).unwrap();
        let sender = signer.address();
        let predicates = vec![Predicate::BlockNumber { op: Op::Le, value: U256::from(9) }];
        let sign = |chain_id| {
            signer.sign_hash_sync(&Validity::signing_hash(chain_id, HASH, &predicates)).unwrap()
        };
        let with = |signature| Validity { predicates: predicates.clone(), signature };
        let bare = Validity { predicates: Vec::new(), signature: None };
        let check = |validity: &Validity, mode, chain_id, trusted| {
            validity.authorize(mode, chain_id, HASH, sender, trusted)
        };
        let signed = with(Some(sign(8453)));
        let foreign = with(Some(sign(1)));
        let unsigned = with(None);
        let high_s = {
            let signature = sign(8453);
            let n = U256::from_be_slice(&alloy_primitives::hex!(
                "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"
            ));
            with(Some(Signature::new(signature.r(), n - signature.s(), !signature.v())))
        };

        use ValiditySignatureMode::*;
        assert_eq!(check(&foreign, Off, Some(8453), false), Ok(()), "off ignores signatures");
        assert_eq!(check(&unsigned, VerifyIfPresent, Some(8453), false), Ok(()));
        assert_eq!(check(&signed, VerifyIfPresent, Some(8453), false), Ok(()));
        assert_eq!(
            check(&foreign, VerifyIfPresent, Some(8453), false),
            Err(ValidityError::InvalidSignature)
        );
        assert_eq!(
            check(&high_s, VerifyIfPresent, Some(8453), false),
            Err(ValidityError::InvalidSignature)
        );
        assert_eq!(
            check(&unsigned, Required, Some(8453), false),
            Err(ValidityError::MissingSignature)
        );
        assert_eq!(check(&signed, Required, Some(8453), false), Ok(()));
        assert_eq!(check(&signed, Required, None, false), Err(ValidityError::MissingChainId));
        assert_eq!(
            check(&bare, Required, Some(8453), false),
            Ok(()),
            "no predicates, nothing to sign"
        );
        let stray = Validity { predicates: Vec::new(), signature: Some(sign(8453)) };
        assert_eq!(
            check(&stray, VerifyIfPresent, Some(8453), false),
            Err(ValidityError::UnexpectedSignature)
        );
        assert_eq!(
            check(&foreign, Required, Some(8453), true),
            Ok(()),
            "a trusted forward is not re-verified"
        );
        assert_eq!(
            check(&unsigned, Required, Some(8453), true),
            Err(ValidityError::MissingSignature)
        );
    }
}
