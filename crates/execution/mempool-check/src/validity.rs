//! Predicates as submitted, encoded for EIP-712 signing and represented in the pool.

use core::{fmt, str::FromStr};

use alloy_primitives::{Address, B256, Signature, U256};
use alloy_sol_types::{SolStruct, eip712_domain, sol};
use base_mempool::{Field, Op, Predicate, StorageSlot, Subject};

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

/// A predicate before the check validates its fields and converts it to a pool [`Predicate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmittedPredicate {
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
        /// Storage slot read.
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

/// Why submitted predicates or their signature are refused. Each refusal that concerns one
/// predicate names its position in the submission (`index`). The messages are those of the raw
/// validity ingress with the mempool off, so a wallet reads the same refusal either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ValidityError {
    /// A storage mask that is empty or not one run of whole bytes.
    #[error("storage predicate at index {index} does not mask one run of whole bytes")]
    SplitMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A storage value with bits outside its mask: it can never match.
    #[error("storage predicate at index {index} has value bits set outside its mask")]
    ValueOutsideMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A flashblock-index predicate.
    #[error(
        "flashblock_index predicate at index {index} is not supported: Base no longer builds flashblocks"
    )]
    FlashblockIndex {
        /// Position of the predicate.
        index: usize,
    },
    /// The policy requires a signature and there is none.
    #[error("validity predicates require a sender signature")]
    MissingSignature,
    /// A signature without predicates.
    #[error("validity signature requires non-empty predicates")]
    UnexpectedSignature,
    /// Signed predicates on a transaction that commits to no chain.
    #[error("signed validity predicates require a chain-protected transaction")]
    MissingChainId,
    /// A signature that is malleable or not from the sender.
    #[error("invalid validity signature: must be signed by the transaction sender")]
    InvalidSignature,
    /// Predicates without a block-number upper bound: the transaction would never expire.
    #[error("validity transactions require a block-number predicate with an upper bound")]
    MissingExpiry,
    /// The tightest block-number upper bound is before the block being built.
    #[error(
        "block-number predicate at index {index} already expired: last satisfiable block {bound} has already been built"
    )]
    Expired {
        /// Position of the predicate.
        index: usize,
        /// The last block number at which it can hold.
        bound: U256,
    },
    /// The tightest block-number upper bound is further after the block being built than
    /// [`Validity::MAX_EXPIRY_SECS`] of blocks.
    #[error(
        "block-number predicate at index {index} expires too far in the future: last satisfiable block {bound} exceeds the maximum validity window of {} seconds",
        Validity::MAX_EXPIRY_SECS
    )]
    ExpiryTooFar {
        /// Position of the predicate.
        index: usize,
        /// The last block number at which it can hold.
        bound: U256,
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

/// The predicates submitted with a transaction, and the sender's optional signature over them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validity {
    /// The predicates; all must hold at inclusion.
    pub predicates: Vec<SubmittedPredicate>,
    /// The sender's EIP-712 signature over the predicates and the transaction hash.
    pub signature: Option<Signature>,
}

impl SubmittedPredicate {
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

    /// The predicate as the pool reads it. `index` is its position, for errors.
    ///
    /// A storage mask must be one run of bits: the pool compares a field as one unsigned
    /// number.
    pub fn pool_predicate(&self, index: usize) -> Result<Predicate, ValidityError> {
        Ok(match *self {
            Self::Balance { address, op, value } => {
                Predicate::new(Subject::Balance(address), op, value)
            }
            Self::Nonce { address, op, value } => {
                Predicate::new(Subject::Nonce(address), op, value)
            }
            Self::BlockNumber { op, value } => Predicate::new(Subject::Number, op, value),
            Self::Storage { address, slot, mask, op, value } => {
                let field = Field::from_mask(mask).ok_or(ValidityError::SplitMask { index })?;
                if !(value & !mask).is_zero() {
                    return Err(ValidityError::ValueOutsideMask { index });
                }
                let subject = Subject::Storage(StorageSlot { address, slot }, field);
                Predicate::new(subject, op, field.read(value))
            }
            Self::FlashblockIndex { .. } => return Err(ValidityError::FlashblockIndex { index }),
        })
    }

    /// The submitted form of a predicate the pool reads: the inverse of
    /// [`Self::pool_predicate`].
    pub fn from_pool(predicate: &Predicate) -> Self {
        let (op, value) = (predicate.op(), predicate.value());
        match predicate.subject() {
            Subject::Balance(address) => Self::Balance { address, op, value },
            Subject::Nonce(address) => Self::Nonce { address, op, value },
            Subject::Number => Self::BlockNumber { op, value },
            Subject::Storage(slot, field) => Self::Storage {
                address: slot.address,
                slot: slot.slot,
                mask: field.mask(),
                op,
                value: field.place(value),
            },
        }
    }
}

impl Validity {
    /// Longest a transaction with predicates may wait for inclusion, in seconds.
    pub const MAX_EXPIRY_SECS: u64 = 60;

    /// Checks that predicates expire: one of them bounds the block number from above (`<`, `<=`
    /// or `=`), and the tightest such bound is neither before `next_block`, the block being
    /// built, nor more than [`Self::MAX_EXPIRY_SECS`] of blocks at `block_interval_ms` after it.
    /// A transaction without predicates passes.
    pub fn check_expiry(
        &self,
        next_block: u64,
        block_interval_ms: u64,
    ) -> Result<(), ValidityError> {
        if self.predicates.is_empty() {
            return Ok(());
        }
        let (index, bound) = self
            .predicates
            .iter()
            .enumerate()
            .filter_map(|(index, predicate)| match *predicate {
                SubmittedPredicate::BlockNumber { op: Op::Lt, value } => {
                    Some((index, value.saturating_sub(U256::from(1))))
                }
                SubmittedPredicate::BlockNumber { op: Op::Le | Op::Eq, value } => {
                    Some((index, value))
                }
                _ => None,
            })
            .min_by_key(|&(_, bound)| bound)
            .ok_or(ValidityError::MissingExpiry)?;
        if bound < U256::from(next_block) {
            return Err(ValidityError::Expired { index, bound });
        }
        let blocks = (Self::MAX_EXPIRY_SECS * 1_000).div_ceil(block_interval_ms);
        if bound > U256::from(next_block.saturating_add(blocks)) {
            return Err(ValidityError::ExpiryTooFar { index, bound });
        }
        Ok(())
    }

    /// The predicates as the pool reads them, in order. The replica RPC bounds how many a
    /// transaction carries before it reaches the check.
    pub fn pool_predicates(&self) -> Result<Vec<Predicate>, ValidityError> {
        self.predicates
            .iter()
            .enumerate()
            .map(|(index, predicate)| predicate.pool_predicate(index))
            .collect()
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
    pub fn signing_hash(chain_id: u64, tx_hash: B256, predicates: &[SubmittedPredicate]) -> B256 {
        let mut validity: Vec<ValidityPredicate> =
            predicates.iter().map(SubmittedPredicate::signed).collect();
        validity.sort_by_cached_key(SolStruct::eip712_hash_struct);
        let message = ValidityAuthorization { transactionHash: tx_hash, validity };
        message.eip712_signing_hash(&eip712_domain! {
            name: "Base Transaction Validity",
            version: "1",
            chain_id: chain_id,
        })
    }
}
