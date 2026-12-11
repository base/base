//! What the pool knows about a transaction: the five properties every pool rule reads.

use alloy_primitives::{Address, B256, TxHash, U256};

use crate::{Cond, Key, Predicate, Prices, StorageSlot};

/// Most user conditions one transaction may carry, after normalization: the pool numbers a
/// transaction's conditions with a `u8`, its three built-in ones (base fee, window start and
/// end) first. The builder RPC sets the bound users meet, well below this one.
pub const MAX_CONDITIONS: usize = u8::MAX as usize + 1 - 3;

/// Bytes one user condition holds in the mempool beyond the transaction's encoding. A
/// transaction's size counts them, so the validity byte budget bounds the memory of the
/// conditions the pool holds, and so the conditions a build can meet.
///
/// Measured, not derived: the mempool holding transactions with 63 conditions each takes 547
/// bytes of heap per condition more than holding the same transactions without (the
/// `memory` test of `base-mempool-actor`, which fails if a condition outgrows this). The
/// predicate as the transaction carries it, the live condition and its index entry take 280 of
/// them; the rest is the allocations around them. A benchmark of resident memory found 330-380
/// bytes per condition with the system allocator; the heap count is the exact one.
pub const COND_BYTES: u32 = 560;

/// Fee terms are clamped to this bound before ranking. A fee per gas this high can never be
/// funded, so the clamp changes no outcome, and it keeps every rank computation exact in `i128`.
pub const MAX_RANK_TERM: u128 = 1 << 120;

/// What inclusion consumes. Two transactions with the same slot cannot both be included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// A position in the sender's account nonce sequence.
    Nonce(u64),
    /// A position in a sequence whose next value is the word stored at the slot, such as a
    /// nonce channel of a Base transaction. Including the transaction at that position sets the
    /// word to the position plus one. The slot commits to the sender, so it alone names the
    /// sequence. A word above `u64::MAX` reads as `u64::MAX`, a position no transaction takes.
    Channel(StorageSlot, u64),
    /// A one-time id. Inclusion records it in one chain-wide set, and the id commits to the
    /// sender, so the id alone names the slot. The transaction's window must end, so it cannot
    /// occupy the pool forever.
    Once(B256),
}

impl Slot {
    /// Position in its lane; zero for a one-time id, which is alone in its lane.
    pub const fn nonce(&self) -> u64 {
        match *self {
            Self::Nonce(nonce) | Self::Channel(_, nonce) => nonce,
            Self::Once(_) => 0,
        }
    }
}

/// A lane: an account's nonce sequence, a sequence stored at a slot, or the single transaction
/// holding a one-time id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneKey {
    /// The nonce sequence of an account.
    Nonce(Address),
    /// The sequence whose next value is the word at this slot.
    Channel(StorageSlot),
    /// A one-time id.
    Once(B256),
}

impl LaneKey {
    /// The state key holding the lane's next position: the account nonce, or the slot of a
    /// channel. A one-time id has none.
    pub const fn cursor(&self) -> Option<Key> {
        match *self {
            Self::Nonce(address) => Some(Key::Nonce(address)),
            Self::Channel(slot) => Some(Key::Storage(slot)),
            Self::Once(_) => None,
        }
    }
}

/// The capacity a transaction uses. Each budget has its own limits. An eviction picks its victim
/// within the newcomer's budget, but takes the victim's whole lane suffix, across budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Budget {
    /// Transactions without user conditions.
    Regular,
    /// Transactions with user conditions.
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

/// The accounts a transaction names: its sender and, if any, its sponsor. The sender pays the
/// value it sends and the coinbase tip; the fee payer (the sponsor, or else the sender) pays gas,
/// L1 and operator fees. An account a transaction only touches, such as an EIP-7702 authority,
/// is not named: a block that changes it updates its own transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accounts {
    /// The sender.
    pub sender: Charge,
    /// The account paying the fees instead of the sender, if any.
    pub sponsor: Option<Charge>,
}

impl Accounts {
    /// A sender paying for itself.
    pub const fn sender(account: Address, value: U256) -> Self {
        Self { sender: Charge { account, value }, sponsor: None }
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
    /// The sponsor is the sender.
    #[error("account charged twice")]
    DuplicateAccount,
    /// More than [`MAX_CONDITIONS`] user conditions.
    #[error("too many conditions")]
    TooManyConditions,
    /// A user condition no value satisfies.
    #[error("condition can never hold")]
    NeverHolds,
    /// The window ends before it starts.
    #[error("empty time window")]
    EmptyWindow,
    /// A one-time id with a window that never ends.
    #[error("one-time id without an end of window")]
    UnboundedOnce,
}

/// The five properties check reduces a transaction to; the pool rules read nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    hash: TxHash,
    size: u32,
    slot: Slot,
    fees: Fees,
    /// The sender first, then the sponsor if any.
    charges: Vec<Charge>,
    window: Window,
    preds: Vec<Predicate>,
    budget: Budget,
}

impl Facts {
    /// Builds the facts of one transaction of `size` encoded bytes, checking that they are
    /// consistent.
    ///
    /// User conditions are stored in normal form (see [`Cond::predicates`]): one that holds for
    /// every value is dropped and one that never holds is refused. The budget follows from the
    /// remaining conditions, so the caller cannot place a transaction in the wrong budget. The
    /// protocol window is not a user condition: it leaves the transaction in its budget.
    pub fn new(
        hash: TxHash,
        size: u32,
        slot: Slot,
        fees: Fees,
        accounts: Accounts,
        window: Window,
        conds: &[Cond],
    ) -> Result<Self, FactsError> {
        if fees.max_priority_fee_per_gas > fees.max_fee_per_gas {
            return Err(FactsError::TipAboveFeeCap);
        }
        if fees.gas_limit == 0 {
            return Err(FactsError::ZeroGasLimit);
        }
        if accounts.sponsor.is_some_and(|sponsor| sponsor.account == accounts.sender.account) {
            return Err(FactsError::DuplicateAccount);
        }
        let charges: Vec<Charge> =
            core::iter::once(accounts.sender).chain(accounts.sponsor).collect();
        if window.first_ms > window.last_ms {
            return Err(FactsError::EmptyWindow);
        }
        if matches!(slot, Slot::Once(_)) && !window.ends() {
            return Err(FactsError::UnboundedOnce);
        }
        let mut preds = Vec::with_capacity(conds.len());
        for cond in conds {
            preds.extend(cond.predicates().ok_or(FactsError::NeverHolds)?);
        }
        if preds.len() > MAX_CONDITIONS {
            return Err(FactsError::TooManyConditions);
        }
        let budget = if preds.is_empty() { Budget::Regular } else { Budget::Validity };
        let size = size.saturating_add(preds.len() as u32 * COND_BYTES);
        Ok(Self { hash, size, slot, fees, charges, window, preds, budget })
    }

    /// Transaction hash.
    pub const fn hash(&self) -> TxHash {
        self.hash
    }

    /// Bytes it holds in the pool: its encoding and [`COND_BYTES`] per user condition.
    pub const fn size(&self) -> u32 {
        self.size
    }

    /// What inclusion consumes.
    pub const fn slot(&self) -> Slot {
        self.slot
    }

    /// The sender.
    pub fn sender(&self) -> Address {
        self.charges[0].account
    }

    /// The account paying gas, L1 and operator fees.
    pub fn fee_payer(&self) -> Address {
        self.charges[self.charges.len() - 1].account
    }

    /// The lane the slot belongs to.
    pub fn lane_key(&self) -> LaneKey {
        match self.slot {
            Slot::Nonce(_) => LaneKey::Nonce(self.sender()),
            Slot::Channel(slot, _) => LaneKey::Channel(slot),
            Slot::Once(id) => LaneKey::Once(id),
        }
    }

    /// Fee fields.
    pub const fn fees(&self) -> &Fees {
        &self.fees
    }

    /// One charge per named account: the sender first, then the sponsor if any.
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

    /// The protocol window.
    pub const fn window(&self) -> Window {
        self.window
    }

    /// User conditions, in normal form.
    pub fn preds(&self) -> &[Predicate] {
        &self.preds
    }

    /// The budget it uses.
    pub const fn budget(&self) -> Budget {
        self.budget
    }

    /// Every key a user condition reads.
    pub fn keys(&self) -> impl Iterator<Item = Key> + '_ {
        self.preds.iter().map(|pred| pred.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, Op, StorageSlot, Subject, Test};

    const ALICE: Address = Address::repeat_byte(0xa1);
    const BOB: Address = Address::repeat_byte(0xb0);

    fn fees() -> Fees {
        Fees {
            gas_limit: 21_000,
            max_fee_per_gas: 10,
            max_priority_fee_per_gas: 1,
            coinbase_tip: U256::from(5),
            l1_units: 0,
        }
    }

    fn facts_of(accounts: Accounts, window: Window, conds: &[Cond]) -> Result<Facts, FactsError> {
        let slot = Slot::Nonce(0);
        Facts::new(TxHash::ZERO, 100, slot, fees(), accounts, window, conds)
    }

    #[test]
    fn roles_set_who_pays_what() {
        let accounts = Accounts {
            sender: Charge { account: ALICE, value: U256::from(7) },
            sponsor: Some(Charge { account: BOB, value: U256::ZERO }),
        };
        let facts = facts_of(accounts, Window::ANY, &[]).unwrap();
        assert_eq!((facts.sender(), facts.fee_payer()), (ALICE, BOB));
        let prices = Prices::ZERO;
        assert_eq!(facts.cost(0, &prices), U256::from(7 + 5));
        assert_eq!(facts.cost(1, &prices), U256::from(21_000 * 10));
        let alone = facts_of(Accounts::sender(ALICE, U256::ZERO), Window::ANY, &[]).unwrap();
        assert_eq!(alone.cost(0, &prices), U256::from(21_000 * 10 + 5));
    }

    #[test]
    fn the_sponsor_is_not_the_sender() {
        let mut accounts = Accounts::sender(ALICE, U256::ZERO);
        accounts.sponsor = Some(Charge { account: ALICE, value: U256::ZERO });
        assert_eq!(facts_of(accounts, Window::ANY, &[]), Err(FactsError::DuplicateAccount));
    }

    #[test]
    fn conditions_are_normalized_once() {
        let sender = || Accounts::sender(ALICE, U256::ZERO);
        let always = Cond { subject: Subject::Balance(ALICE), op: Op::Ge, value: U256::ZERO };
        let regular = facts_of(sender(), Window::ANY, &[always]).unwrap();
        assert_eq!(regular.budget(), Budget::Regular);
        assert!(regular.preds().is_empty());

        let never = Cond { subject: Subject::Number, op: Op::Lt, value: U256::ZERO };
        assert_eq!(facts_of(sender(), Window::ANY, &[never]), Err(FactsError::NeverHolds));

        let at = Cond { subject: Subject::Number, op: Op::Eq, value: U256::from(9) };
        let slot = StorageSlot { address: BOB, slot: U256::ZERO };
        let field = Field::new(0, 8).unwrap();
        let storage = Cond { subject: Subject::Storage(slot, field), op: Op::Eq, value: U256::ONE };
        let validity = facts_of(sender(), Window::ANY, &[at, storage]).unwrap();
        assert_eq!(validity.budget(), Budget::Validity);
        let tests: Vec<Test> = validity.preds().iter().map(|pred| pred.test).collect();
        assert_eq!(
            tests,
            vec![
                Test::NotBelow(U256::from(9)),
                Test::Below(U256::from(10)),
                Test::Equal(U256::ONE)
            ]
        );
    }

    #[test]
    fn window_stays_out_of_the_budget() {
        let sender = || Accounts::sender(ALICE, U256::ZERO);
        let window = Window { first_ms: 10, last_ms: 20 };
        assert_eq!(facts_of(sender(), window, &[]).unwrap().budget(), Budget::Regular);
        let empty = Window { first_ms: 21, last_ms: 20 };
        assert_eq!(facts_of(sender(), empty, &[]), Err(FactsError::EmptyWindow));
        let once = |window| {
            let slot = Slot::Once(B256::repeat_byte(1));
            Facts::new(TxHash::ZERO, 100, slot, fees(), sender(), window, &[])
        };
        assert_eq!(once(Window::ANY), Err(FactsError::UnboundedOnce));
        assert!(once(window).is_ok());
    }
}
