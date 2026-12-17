//! A predicate is a comparison submitted with a transaction. The pool derives conditions
//! from predicates, the max fee and the protocol window to decide when the transaction can run.

use alloy_primitives::{Address, U256};

use crate::{ConditionSource, Unmet, Window};

/// One storage slot of one contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StorageSlot {
    /// Contract.
    pub address: Address,
    /// Slot.
    pub slot: U256,
}

/// A contiguous run of whole bytes inside a 256-bit word, read as an unsigned number.
///
/// Storage predicates compare one field of a storage slot. Masks are limited to one run of bits so
/// that a field reads as one unsigned number, which ordered tests compare. The run starts and ends
/// on a byte boundary because Solidity and Vyper lay storage out in whole bytes, so no compiled
/// field needs less. This bounds a storage slot to 32 * 33 / 2 = 528 distinct fields, and a write
/// to an indexed storage slot visits each of its fields: 528 visits cost about 31 µs where
/// unaligned runs allowed 32,896 and 3.5 ms (measured, release build, `Thresholds::flips`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Field {
    /// First byte, counted from the least significant.
    offset: u8,
    /// Number of bytes, 1 to 32.
    width: u8,
}

impl Field {
    /// The whole word.
    pub const FULL: Self = Self { offset: 0, width: 32 };

    /// The `width` bits starting at bit `offset`, or `None` if they do not fit in a word or do
    /// not start and end on a byte boundary.
    pub const fn new(offset: u8, width: u16) -> Option<Self> {
        if width == 0
            || !offset.is_multiple_of(8)
            || !width.is_multiple_of(8)
            || offset as u16 + width > 256
        {
            return None;
        }
        Some(Self { offset: offset / 8, width: (width / 8) as u8 })
    }

    /// The field selected by `mask`, or `None` if its set bits are not one run of whole bytes.
    pub fn from_mask(mask: U256) -> Option<Self> {
        if mask.is_zero() {
            return None;
        }
        let offset = mask.trailing_zeros();
        let width = 256 - offset - mask.leading_zeros();
        let field = Self::new(offset as u8, width as u16)?;
        (field.mask() == mask).then_some(field)
    }

    /// The first bit.
    const fn offset_bits(self) -> usize {
        self.offset as usize * 8
    }

    /// The mask selecting this field in place.
    pub fn mask(self) -> U256 {
        let ones = if self.width == 32 {
            U256::MAX
        } else {
            (U256::from(1) << (self.width as usize * 8)) - U256::from(1)
        };
        ones << self.offset_bits()
    }

    /// The largest value the field holds.
    pub fn max(self) -> U256 {
        self.mask() >> self.offset_bits()
    }

    /// This field of `word`, shifted down to bit zero.
    pub fn read(self, word: U256) -> U256 {
        if self.width == 32 { word } else { (word & self.mask()) >> self.offset_bits() }
    }

    /// `value` shifted up into this field: the inverse of [`Self::read`] for a value the field
    /// holds.
    pub fn place(self, value: U256) -> U256 {
        value << self.offset_bits()
    }
}

/// A value a condition can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    /// Account balance.
    Balance(Address),
    /// Account nonce.
    Nonce(Address),
    /// Storage slot.
    Storage(StorageSlot),
    /// Timestamp of the next block, in milliseconds.
    Timestamp,
    /// Number of the next block.
    Number,
    /// Base fee per gas of the next block.
    BaseFeePerGas,
}

impl Key {
    /// Whether the value never decreases while the chain extends. A condition on such a value
    /// that is false and needs a lower value can never hold again: the transaction expired.
    pub const fn is_monotone(self) -> bool {
        matches!(self, Self::Timestamp | Self::Number)
    }

    /// Whether the value belongs to chain state, as opposed to the next block's environment.
    pub const fn is_state(self) -> bool {
        matches!(self, Self::Balance(_) | Self::Nonce(_) | Self::Storage(_))
    }
}

/// What a predicate reads: a key, and for storage, one field of the storage slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subject {
    /// Account balance.
    Balance(Address),
    /// Account nonce.
    Nonce(Address),
    /// One field of a storage slot.
    Storage(StorageSlot, Field),
    /// Number of the next block.
    Number,
}

impl Subject {
    /// The value read.
    pub const fn key(self) -> Key {
        match self {
            Self::Balance(address) => Key::Balance(address),
            Self::Nonce(address) => Key::Nonce(address),
            Self::Storage(slot, _) => Key::Storage(slot),
            Self::Number => Key::Number,
        }
    }

    /// The part of the value read.
    pub const fn field(self) -> Field {
        match self {
            Self::Storage(_, field) => field,
            _ => Field::FULL,
        }
    }
}

/// A comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

/// What kind of value a predicate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubjectKind {
    /// Account balance.
    Balance,
    /// Account nonce.
    Nonce,
    /// One field of a storage slot.
    Storage,
    /// Number of the next block.
    Number,
}

/// A predicate: a submitted comparison (`subject op value`) that must hold at inclusion.
///
/// A pooled transaction holds its predicates in this form only, so the subject is stored flat
/// (88 bytes instead of 104 for an enum of subjects) and read back with [`Self::subject`]. Every
/// predicate is built with [`Self::new`], which zeroes the parts its subject does not use, so
/// equal predicates compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Predicate {
    value: U256,
    slot: U256,
    address: Address,
    kind: SubjectKind,
    op: Op,
    field: Field,
}

/// What a comparison reduces to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// It holds for every value, or for none.
    Constant(bool),
    /// It depends on the value.
    Test(Test),
}

impl Predicate {
    /// The predicate `subject op value`, with `value` in the units of the subject's field.
    pub const fn new(subject: Subject, op: Op, value: U256) -> Self {
        let (kind, address, slot, field) = match subject {
            Subject::Balance(address) => (SubjectKind::Balance, address, U256::ZERO, Field::FULL),
            Subject::Nonce(address) => (SubjectKind::Nonce, address, U256::ZERO, Field::FULL),
            Subject::Storage(slot, field) => (SubjectKind::Storage, slot.address, slot.slot, field),
            Subject::Number => (SubjectKind::Number, Address::ZERO, U256::ZERO, Field::FULL),
        };
        Self { value, slot, address, kind, op, field }
    }

    /// What is read.
    pub const fn subject(&self) -> Subject {
        match self.kind {
            SubjectKind::Balance => Subject::Balance(self.address),
            SubjectKind::Nonce => Subject::Nonce(self.address),
            SubjectKind::Storage => {
                Subject::Storage(StorageSlot { address: self.address, slot: self.slot }, self.field)
            }
            SubjectKind::Number => Subject::Number,
        }
    }

    /// How it is compared.
    pub const fn op(&self) -> Op {
        self.op
    }

    /// The right-hand side, in the units of the subject's field.
    pub const fn value(&self) -> U256 {
        self.value
    }

    /// The comparison in normal form. It is constant when the value read, which lies between
    /// zero and its field's maximum, cannot change its result.
    pub fn form(&self) -> Form {
        let v = self.value;
        let max = self.field.max();
        match self.op {
            Op::Lt | Op::Ne if v > max => Form::Constant(true),
            Op::Ge | Op::Eq if v > max => Form::Constant(false),
            Op::Lt if v.is_zero() => Form::Constant(false),
            Op::Lt => Form::Test(Test::Below(v)),
            Op::Le if v >= max => Form::Constant(true),
            Op::Le => Form::Test(Test::Below(v + U256::from(1))),
            Op::Gt if v >= max => Form::Constant(false),
            Op::Gt => Form::Test(Test::NotBelow(v + U256::from(1))),
            Op::Ge if v.is_zero() => Form::Constant(true),
            Op::Ge => Form::Test(Test::NotBelow(v)),
            Op::Eq => Form::Test(Test::Equal(v)),
            Op::Ne => Form::Test(Test::NotEqual(v)),
        }
    }

    /// The conditions this predicate stands for, or `None` if it can never hold.
    ///
    /// A predicate that holds for every value stands for no condition. An equality on a value
    /// that only grows (time, block number) stands for `>=` and `<=`: a growing value can jump
    /// over the expected one, which an equality test never sees flip, while the upper bound
    /// flips when the value passes it, so the transaction expires on time.
    pub fn conditions(&self) -> Option<impl Iterator<Item = Condition> + use<>> {
        let (key, field) = (self.subject().key(), self.field);
        let parts = if self.op == Op::Eq && key.is_monotone() {
            [Some(Self { op: Op::Ge, ..*self }), Some(Self { op: Op::Le, ..*self })]
        } else {
            [Some(*self), None]
        };
        let mut tests = [None, None];
        for (test, part) in tests.iter_mut().zip(parts.into_iter().flatten()) {
            match part.form() {
                Form::Constant(false) => return None,
                Form::Constant(true) => {}
                Form::Test(form) => *test = Some(form),
            }
        }
        Some(tests.into_iter().flatten().map(move |test| Condition { key, field, test }))
    }
}

/// A comparison in normal form. Ordered tests share one threshold form, so a change of the
/// value from `a` to `b` flips exactly the ordered tests whose threshold is in `(min, max]`, and
/// the equality tests on `a` or `b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Test {
    /// `x < t`
    Below(U256),
    /// `x >= t`
    NotBelow(U256),
    /// `x == v`
    Equal(U256),
    /// `x != v`
    NotEqual(U256),
}

impl Test {
    /// Whether the test holds for `x`.
    pub fn holds(self, x: U256) -> bool {
        match self {
            Self::Below(t) => x < t,
            Self::NotBelow(t) => x >= t,
            Self::Equal(v) => x == v,
            Self::NotEqual(v) => x != v,
        }
    }

    /// Whether the test fails for `x` and for every larger value.
    pub fn fails_from(self, x: U256) -> bool {
        match self {
            Self::Below(t) => x >= t,
            Self::Equal(v) => x > v,
            Self::NotBelow(_) | Self::NotEqual(_) => false,
        }
    }
}

/// A condition is a normalized test on one field of a chain or block value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Condition {
    /// The value read.
    pub key: Key,
    /// The part of the value read.
    pub field: Field,
    /// The test.
    pub test: Test,
}

impl Condition {
    /// The condition a max fee of `max_fee_per_gas` puts on the base fee: at most the max fee.
    pub fn max_fee_per_gas(max_fee_per_gas: u128) -> Self {
        let test = Test::Below(U256::from(max_fee_per_gas) + U256::from(1));
        Self { key: Key::BaseFeePerGas, field: Field::FULL, test }
    }

    /// Whether the condition holds when its key has value `value`.
    pub fn holds(&self, value: U256) -> bool {
        self.test.holds(self.field.read(value))
    }

    /// Whether the condition fails at `value` and can never hold again: its key only grows and
    /// the test needs a lower value.
    pub fn expired(&self, value: U256) -> bool {
        self.key.is_monotone() && self.test.fails_from(self.field.read(value))
    }
}

/// What the pool reads of a transaction to derive its conditions: its submitted predicates
/// and its protocol window. The pool stores neither the conditions nor their kinds. It
/// derives them from these whenever it needs them, so they cannot drift from the transaction.
///
/// A transaction numbers its conditions in one order: the max fee against the base fee first
/// (number 0), then the bounds of its window, then the conditions of its predicates in
/// submission order. Implementors provide the first two methods only.
pub trait Conditional {
    /// The predicates, in submission order.
    fn predicates(&self) -> &[Predicate];

    /// The protocol window.
    fn window(&self) -> Window;

    /// Every condition, in number order, for a max fee of `max_fee_per_gas`.
    fn conditions(&self, max_fee_per_gas: u128) -> impl Iterator<Item = Condition> + '_ {
        core::iter::once(Condition::max_fee_per_gas(max_fee_per_gas))
            .chain(self.window().conditions())
            .chain(self.predicate_conditions().map(|(_, condition)| condition))
    }

    /// The conditions of its predicates, each with its number. A predicate that can never hold
    /// stands for none here: the pool refuses it before it numbers anything.
    fn predicate_conditions(&self) -> impl Iterator<Item = (usize, Condition)> + '_ {
        let first = 1 + self.window().conditions().count();
        self.predicates()
            .iter()
            .flat_map(|predicate| predicate.conditions().into_iter().flatten())
            .enumerate()
            .map(move |(index, condition)| (first + index, condition))
    }

    /// Where the condition numbered `number` comes from: the max fee, the window, or the
    /// position of the predicate among [`Self::predicates`]. Walks the predicates, so it serves
    /// the answer to a refusal, not a pool walk.
    fn source(&self, number: usize) -> ConditionSource {
        let window = self.window().conditions().count();
        let Some(mut rest) = number.checked_sub(1 + window) else {
            return if number == 0 { ConditionSource::MaxFee } else { ConditionSource::Window };
        };
        for (index, predicate) in self.predicates().iter().enumerate() {
            let count = predicate.conditions().map_or(0, Iterator::count);
            if rest < count {
                return ConditionSource::Predicate(index);
            }
            rest -= count;
        }
        unreachable!("condition {number} is numbered by this transaction")
    }

    /// Its predicate conditions on state keys, the ones a block's own writes can change, each
    /// with whether it holds, `unmet` being the conditions that do not.
    fn state_conditions(&self, unmet: Unmet) -> impl Iterator<Item = (Condition, bool)> + '_ {
        self.predicate_conditions()
            .filter(|(_, condition)| condition.key.is_state())
            .map(move |(index, condition)| (condition, !unmet.contains(index)))
    }
}
