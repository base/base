//! What the pool knows about a transaction: the five properties every pool rule reads.

use alloy_primitives::{Address, B256, TxHash, U256};

use crate::{Cond, Prices, Subject};

/// Most user conditions one transaction may carry.
pub const MAX_CONDITIONS: usize = 64;

/// Fee terms are clamped to this bound before ranking. A fee per gas this high can never be
/// funded, so the clamp changes no outcome, and it keeps every rank computation exact in `i128`.
pub const MAX_RANK_TERM: u128 = 1 << 120;

/// A nonce sequence: the sender and the nonce key. Classic transactions use key zero, which
/// follows the account nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LaneId {
    /// Account whose sequence this is.
    pub sender: Address,
    /// Nonce key; zero is the account nonce.
    pub key: U256,
}

impl LaneId {
    /// The lane of the account nonce.
    pub const fn account(sender: Address) -> Self {
        Self { sender, key: U256::ZERO }
    }
}

/// What inclusion consumes. Two transactions with the same slot cannot both be included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// A position in a nonce sequence.
    Nonce {
        /// The sequence.
        lane: LaneId,
        /// Position in the sequence.
        nonce: u64,
    },
    /// A one-time id. It carries a deadline, so it cannot occupy the pool forever.
    Once {
        /// The id inclusion records on chain.
        id: B256,
        /// Last block timestamp, in milliseconds, at which the transaction can be included.
        deadline_ms: u64,
    },
}

impl Slot {
    /// The lane the slot belongs to.
    pub const fn lane_key(&self) -> LaneKey {
        match *self {
            Self::Nonce { lane, .. } => LaneKey::Nonce(lane),
            Self::Once { id, .. } => LaneKey::Once(id),
        }
    }

    /// Position in its lane; zero for a one-time id, which is alone in its lane.
    pub const fn nonce(&self) -> u64 {
        match *self {
            Self::Nonce { nonce, .. } => nonce,
            Self::Once { .. } => 0,
        }
    }
}

/// A lane: a nonce sequence, or the single transaction holding a one-time id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneKey {
    /// A nonce sequence.
    Nonce(LaneId),
    /// A one-time id.
    Once(B256),
}

/// The capacity a transaction uses. Each budget has its own limits and evicts only within itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Budget {
    /// Transactions without user conditions.
    Regular,
    /// Transactions with user conditions.
    Validity,
}

impl Budget {
    /// Both budgets, in index order.
    pub const ALL: [Self; 2] = [Self::Regular, Self::Validity];

    /// Dense index, for per-budget arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::Regular => 0,
            Self::Validity => 1,
        }
    }
}

/// The fee fields of a transaction, and the size terms its rollup fees are priced on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    /// Gas limit.
    pub gas_limit: u64,
    /// Fee cap per gas.
    pub max_fee_per_gas: u128,
    /// Tip cap per gas; never above the fee cap.
    pub max_priority_fee_per_gas: u128,
    /// Total tip paid to the block producer on top of gas fees (Base transactions only).
    pub coinbase_tip: U256,
    /// Size the L1 data fee is priced on, in the unit of [`Prices::l1`].
    pub l1_units: u64,
}

impl Fees {
    /// Coinbase tip per unit of gas, rounded down and clamped to [`MAX_RANK_TERM`].
    pub fn coinbase_tip_per_gas(&self) -> u128 {
        let per_gas = self.coinbase_tip / U256::from(self.gas_limit.max(1));
        u128::try_from(per_gas).unwrap_or(u128::MAX).min(MAX_RANK_TERM)
    }

    /// Gas fees, L1 data fee and operator fee, at `prices`.
    pub fn rollup_cost(&self, prices: &Prices) -> U256 {
        let gas = U256::from(self.gas_limit);
        gas.saturating_mul(U256::from(self.max_fee_per_gas))
            .saturating_add(prices.l1.apply(U256::from(self.l1_units)))
            .saturating_add(prices.operator.apply(gas))
            .saturating_add(prices.operator_constant)
    }
}

/// What one transaction can take from one account. Every account the transaction names has
/// exactly one charge, possibly empty (an authority that pays nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Charge {
    /// The account.
    pub account: Address,
    /// Value transferred out of the account.
    pub value: U256,
    /// Whether this account pays gas, L1 and operator fees.
    pub pays_fees: bool,
    /// Whether this account pays the coinbase tip.
    pub pays_coinbase_tip: bool,
}

impl Charge {
    /// The most this charge can take at `prices`. This is the only cost function of the pool.
    pub fn cost(&self, fees: &Fees, prices: &Prices) -> U256 {
        let mut cost = self.value;
        if self.pays_fees {
            cost = cost.saturating_add(fees.rollup_cost(prices));
        }
        if self.pays_coinbase_tip {
            cost = cost.saturating_add(fees.coinbase_tip);
        }
        cost
    }
}

/// Why a set of facts is not well formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FactsError {
    /// The tip cap is above the fee cap.
    #[error("tip cap above fee cap")]
    TipAboveFeeCap,
    /// The gas limit is zero.
    #[error("zero gas limit")]
    ZeroGasLimit,
    /// No charge, or not exactly one charge pays the fees.
    #[error("exactly one charge must pay the fees")]
    FeePayer,
    /// A coinbase tip without a payer, or more than one payer.
    #[error("a coinbase tip needs exactly one payer")]
    CoinbaseTipPayer,
    /// Two charges name the same account.
    #[error("account charged twice")]
    DuplicateAccount,
    /// The slot's sender is not among the charges.
    #[error("sender not charged")]
    SenderNotCharged,
    /// More than [`MAX_CONDITIONS`] user conditions.
    #[error("too many conditions")]
    TooManyConditions,
    /// A user condition on a value only the pool sets (base fee, gas limit).
    #[error("condition on a pool-owned value")]
    PoolOwnedSubject,
    /// User conditions in the regular budget, or none in the validity budget.
    #[error("budget does not match conditions")]
    BudgetMismatch,
}

/// The five properties check reduces a transaction to; the pool rules read nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    hash: TxHash,
    size: u32,
    slot: Slot,
    sender: Address,
    fees: Fees,
    charges: Vec<Charge>,
    conds: Vec<Cond>,
    budget: Budget,
}

impl Facts {
    /// Builds the facts of one transaction, checking that they are consistent.
    ///
    /// The budget follows from the conditions: a transaction with user conditions is a validity
    /// transaction, so the caller cannot place it in the wrong budget. An equality on time or
    /// block number is stored as two bounds (see [`Cond::split_monotone_equalities`]).
    pub fn new(
        hash: TxHash,
        size: u32,
        slot: Slot,
        sender: Address,
        fees: Fees,
        charges: Vec<Charge>,
        conds: Vec<Cond>,
    ) -> Result<Self, FactsError> {
        if fees.max_priority_fee_per_gas > fees.max_fee_per_gas {
            return Err(FactsError::TipAboveFeeCap);
        }
        if fees.gas_limit == 0 {
            return Err(FactsError::ZeroGasLimit);
        }
        if charges.iter().filter(|charge| charge.pays_fees).count() != 1 {
            return Err(FactsError::FeePayer);
        }
        let tip_payers = charges.iter().filter(|charge| charge.pays_coinbase_tip).count();
        if tip_payers > 1 || (tip_payers == 0 && !fees.coinbase_tip.is_zero()) {
            return Err(FactsError::CoinbaseTipPayer);
        }
        for (index, charge) in charges.iter().enumerate() {
            if charges[..index].iter().any(|other| other.account == charge.account) {
                return Err(FactsError::DuplicateAccount);
            }
        }
        if !charges.iter().any(|charge| charge.account == sender) {
            return Err(FactsError::SenderNotCharged);
        }
        if let Slot::Nonce { lane, .. } = slot
            && lane.sender != sender
        {
            return Err(FactsError::SenderNotCharged);
        }
        let conds = Cond::split_monotone_equalities(conds);
        if conds.len() > MAX_CONDITIONS {
            return Err(FactsError::TooManyConditions);
        }
        if conds.iter().any(|cond| cond.subject.is_pool_owned()) {
            return Err(FactsError::PoolOwnedSubject);
        }
        let budget = if conds.is_empty() { Budget::Regular } else { Budget::Validity };
        Ok(Self { hash, size, slot, sender, fees, charges, conds, budget })
    }

    /// Transaction hash.
    pub const fn hash(&self) -> TxHash {
        self.hash
    }

    /// Encoded size in bytes.
    pub const fn size(&self) -> u32 {
        self.size
    }

    /// What inclusion consumes.
    pub const fn slot(&self) -> Slot {
        self.slot
    }

    /// The sender.
    pub const fn sender(&self) -> Address {
        self.sender
    }

    /// Fee fields.
    pub const fn fees(&self) -> &Fees {
        &self.fees
    }

    /// One charge per named account.
    pub fn charges(&self) -> &[Charge] {
        &self.charges
    }

    /// User conditions.
    pub fn conds(&self) -> &[Cond] {
        &self.conds
    }

    /// The budget it uses.
    pub const fn budget(&self) -> Budget {
        self.budget
    }

    /// Moves the parts the pool stores out of the facts.
    pub fn into_parts(self) -> (Vec<Charge>, Vec<Cond>) {
        (self.charges, self.conds)
    }

    /// Every state key a user condition reads.
    pub fn subjects(&self) -> impl Iterator<Item = Subject> + '_ {
        self.conds.iter().map(|cond| cond.subject)
    }
}
