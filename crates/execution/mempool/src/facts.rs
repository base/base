//! What the pool knows about a transaction, besides the conditions it derives from it.

use alloy_primitives::{Address, B256, TxHash, U256};

use crate::{Condition, Conditional, Field, Key, Prices, StorageSlot, Test};

/// Most predicate conditions one transaction may carry, after normalization: the pool numbers a
/// transaction's conditions with a `u8`, its three built-in ones (base fee, window start and
/// end) first. The replica RPC sets the bound users meet, well below this one.
pub const MAX_PREDICATE_CONDITIONS: usize = u8::MAX as usize + 1 - 3;

/// Bytes one predicate condition holds in the mempool beyond the transaction's encoding. A
/// transaction's size counts them, so the validity byte budget bounds the memory of the
/// conditions the pool holds, and so the conditions a build can meet.
///
/// Measured, not derived, on the costliest shape: transactions with 63 storage conditions each
/// on slots no other transaction reads, so each condition is alone on its key in the condition
/// index. The mempool then takes 422 bytes of heap per condition more than holding the same
/// transactions without predicates. Most of it is the index's hash table, 153 bytes per key at
/// a load between 7/16 and 7/8, which was about half full in that measurement. At its emptiest,
/// right after it doubles, it takes about 52 bytes more per condition. Conditions on keys other
/// transactions share cost far less: about 125 bytes each.
pub const CONDITION_BYTES: u32 = 480;

/// Fee terms are clamped to this bound before ranking. A fee per gas this high can never be
/// funded, so the clamp changes no outcome, and it keeps every rank computation exact in `i128`.
pub const MAX_RANK_TERM: u128 = 1 << 120;

/// A replay slot: what inclusion consumes. Two transactions with the same replay slot cannot
/// both be included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaySlot {
    /// A position in the sender's account nonce sequence.
    Nonce(u64),
    /// A position in a nonce channel, a sequence whose next nonce is the word stored at the storage
    /// slot, as a Base transaction uses. Including the transaction at that position sets the word
    /// to the position plus one. The storage slot commits to the sender, so it alone names the
    /// sequence. A word above `u64::MAX` reads as `u64::MAX`, a position no transaction takes.
    Channel(StorageSlot, u64),
    /// A one-time id. Inclusion records it in one chain-wide set, and the id commits to the sender,
    /// so the id alone names the replay slot. The transaction's window must end, so it cannot
    /// occupy the pool forever.
    OneTimeId(B256),
}

impl ReplaySlot {
    /// Position in its lane; zero for a one-time id, which is alone in its lane.
    pub const fn nonce(&self) -> u64 {
        match *self {
            Self::Nonce(nonce) | Self::Channel(_, nonce) => nonce,
            Self::OneTimeId(_) => 0,
        }
    }
}

/// A lane: an account's nonce sequence, a nonce channel, or the single transaction holding a
/// one-time id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneKey {
    /// The nonce sequence of an account.
    Nonce(Address),
    /// The nonce channel whose next nonce is the word at this storage slot.
    Channel(StorageSlot),
    /// A one-time id.
    OneTimeId(B256),
}

impl LaneKey {
    /// The state key holding the lane's next nonce: the account nonce, or the storage slot of a
    /// nonce channel. A one-time id has none.
    pub const fn next_nonce_key(&self) -> Option<Key> {
        match *self {
            Self::Nonce(address) => Some(Key::Nonce(address)),
            Self::Channel(slot) => Some(Key::Storage(slot)),
            Self::OneTimeId(_) => None,
        }
    }
}

/// The capacity a transaction uses. Each budget has its own limits. An eviction picks its victim
/// within the newcomer's budget, but takes the victim's whole lane suffix, across budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Budget {
    /// Transactions without predicates.
    Regular,
    /// Transactions with predicates.
    Validity,
}

impl Budget {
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
    /// Max fee per gas.
    pub max_fee_per_gas: u128,
    /// Max priority fee per gas; never above the max fee.
    pub max_priority_fee_per_gas: u128,
    /// Coinbase tip: a total, in wei, paid to the block producer on top of gas fees (Base
    /// transactions only).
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

    /// The most a transaction can take from one account at `prices`: the value it transfers
    /// out, the rollup fees if the account pays them, and the coinbase tip if the account is
    /// the sender. This is the only cost function of the pool.
    pub fn cost(&self, value: U256, pays_fees: bool, is_sender: bool, prices: &Prices) -> U256 {
        let mut cost = value;
        if pays_fees {
            cost = cost.saturating_add(self.rollup_cost(prices));
        }
        if is_sender {
            cost = cost.saturating_add(self.coinbase_tip);
        }
        cost
    }
}

/// One account a transaction names, and the value it transfers out of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Charge {
    /// The account.
    pub account: Address,
    /// Value transferred out of the account.
    pub value: U256,
}

/// The accounts a transaction names: its sender and, if the transaction is sponsored, its payer.
/// The sender pays the value it sends and the coinbase tip; the payer, or else the sender, pays
/// gas, L1 and operator fees. An account a transaction only touches, such as an EIP-7702 authority,
/// is not named: a block that changes it updates its own transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accounts {
    /// The sender.
    pub sender: Charge,
    /// The payer, when it is not the sender: the account paying the fees instead of it.
    pub payer: Option<Charge>,
}

impl Accounts {
    /// A sender paying for itself.
    pub const fn sender(account: Address, value: U256) -> Self {
        Self { sender: Charge { account, value }, payer: None }
    }
}

/// The block timestamps, in milliseconds, at which the protocol lets a transaction be included.
/// Both bounds are inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// First valid timestamp.
    pub first_ms: u64,
    /// Last valid timestamp.
    pub last_ms: u64,
}

impl Window {
    /// Every timestamp.
    pub const ANY: Self = Self { first_ms: 0, last_ms: u64::MAX };

    /// Whether the window has an end.
    pub const fn ends(&self) -> bool {
        self.last_ms != u64::MAX
    }

    /// Its conditions on the next block's timestamp: from its first timestamp, and until its
    /// last, each only when the window has that bound.
    pub fn conditions(self) -> impl Iterator<Item = Condition> {
        let condition = |test| Condition { key: Key::Timestamp, field: Field::FULL, test };
        let first = condition(Test::NotBelow(U256::from(self.first_ms)));
        let last = condition(Test::Below(U256::from(self.last_ms) + U256::from(1)));
        [(self.first_ms > 0).then_some(first), self.ends().then_some(last)].into_iter().flatten()
    }
}

/// Why a set of facts is not well formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FactsError {
    /// The max priority fee is above the max fee.
    #[error("max priority fee per gas higher than max fee per gas")]
    MaxPriorityFeeAboveMaxFee,
    /// The gas limit is zero.
    #[error("zero gas limit")]
    ZeroGasLimit,
    /// The named payer is the sender.
    #[error("account charged twice")]
    DuplicateAccount,
    /// More than [`MAX_PREDICATE_CONDITIONS`] predicate conditions.
    #[error("too many conditions")]
    TooManyConditions,
    /// A predicate condition no value satisfies.
    #[error("condition can never hold")]
    NeverHolds,
    /// The window ends before it starts.
    #[error("empty time window")]
    EmptyWindow,
    /// A one-time id with a window that never ends.
    #[error("one-time id without an end of window")]
    UnboundedOneTimeId,
}

/// The properties check reduces a transaction to. The pool rules read nothing else, apart from
/// the conditions it derives from the transaction itself ([`Conditional`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    hash: TxHash,
    size: u32,
    replay_slot: ReplaySlot,
    fees: Fees,
    /// The sender first, then the payer if any.
    charges: Vec<Charge>,
    budget: Budget,
}

impl Facts {
    /// Builds the facts of `tx`, of `size` encoded bytes, checking that they are consistent.
    ///
    /// Predicates are read in normal form (see
    /// [`Predicate::conditions`](crate::Predicate::conditions)):
    /// one that holds for every value stands for no condition and one that never holds is
    /// refused. The budget follows from the remaining conditions, so the caller cannot place a
    /// transaction in the wrong budget. The protocol window is not a predicate: it leaves the
    /// transaction in its budget.
    pub fn new(
        hash: TxHash,
        size: u32,
        replay_slot: ReplaySlot,
        fees: Fees,
        accounts: Accounts,
        tx: &impl Conditional,
    ) -> Result<Self, FactsError> {
        if fees.max_priority_fee_per_gas > fees.max_fee_per_gas {
            return Err(FactsError::MaxPriorityFeeAboveMaxFee);
        }
        if fees.gas_limit == 0 {
            return Err(FactsError::ZeroGasLimit);
        }
        if accounts.payer.is_some_and(|payer| payer.account == accounts.sender.account) {
            return Err(FactsError::DuplicateAccount);
        }
        let charges: Vec<Charge> =
            core::iter::once(accounts.sender).chain(accounts.payer).collect();
        let window = tx.window();
        if window.first_ms > window.last_ms {
            return Err(FactsError::EmptyWindow);
        }
        if matches!(replay_slot, ReplaySlot::OneTimeId(_)) && !window.ends() {
            return Err(FactsError::UnboundedOneTimeId);
        }
        // A predicate that always holds stands for no condition but is still stored, so its size
        // charges each predicate at least one.
        let (mut conditions, mut charged) = (0, 0);
        for predicate in tx.predicates() {
            let count = predicate.conditions().ok_or(FactsError::NeverHolds)?.count();
            conditions += count;
            charged += count.max(1) as u32;
        }
        if conditions > MAX_PREDICATE_CONDITIONS {
            return Err(FactsError::TooManyConditions);
        }
        let budget = if conditions == 0 { Budget::Regular } else { Budget::Validity };
        let size = size.saturating_add(charged * CONDITION_BYTES);
        Ok(Self { hash, size, replay_slot, fees, charges, budget })
    }

    /// Transaction hash.
    pub const fn hash(&self) -> TxHash {
        self.hash
    }

    /// Bytes it holds in the pool: its encoding and [`CONDITION_BYTES`] per predicate condition,
    /// at least one per predicate.
    pub const fn size(&self) -> u32 {
        self.size
    }

    /// What inclusion consumes.
    pub const fn replay_slot(&self) -> ReplaySlot {
        self.replay_slot
    }

    /// The sender.
    pub fn sender(&self) -> Address {
        self.charges[0].account
    }

    /// The account paying gas, L1 and operator fees.
    pub fn payer(&self) -> Address {
        self.charges[self.charges.len() - 1].account
    }

    /// The lane the replay slot belongs to.
    pub fn lane_key(&self) -> LaneKey {
        match self.replay_slot {
            ReplaySlot::Nonce(_) => LaneKey::Nonce(self.sender()),
            ReplaySlot::Channel(slot, _) => LaneKey::Channel(slot),
            ReplaySlot::OneTimeId(id) => LaneKey::OneTimeId(id),
        }
    }

    /// Fee fields.
    pub const fn fees(&self) -> &Fees {
        &self.fees
    }

    /// One charge per named account: the sender first, then the payer if any.
    pub fn charges(&self) -> &[Charge] {
        &self.charges
    }

    /// Whether the charge at `index` pays the fees.
    pub const fn pays_fees(&self, index: usize) -> bool {
        index + 1 == self.charges.len()
    }

    /// The most the charge at `index` can take at `prices`.
    pub fn cost(&self, index: usize, prices: &Prices) -> U256 {
        self.fees.cost(self.charges[index].value, self.pays_fees(index), index == 0, prices)
    }

    /// The budget it uses.
    pub const fn budget(&self) -> Budget {
        self.budget
    }
}
