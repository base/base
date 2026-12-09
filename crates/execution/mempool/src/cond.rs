//! Conditions: what must hold at inclusion, on one value of the chain or of the next block.

use alloy_primitives::{Address, U256};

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
/// Storage conditions compare one field of a slot. Masks are limited to one run of bits so that
/// a field reads as one unsigned number, which ordered tests compare. The run starts and ends on
/// a byte boundary because Solidity and Vyper lay storage out in whole bytes, so no compiled
/// field needs less. This bounds a slot to 32 * 33 / 2 = 528 distinct fields, and a write to a
/// watched slot visits each of its fields: 528 visits cost about 31 µs where unaligned runs
/// allowed 32,896 and 3.5 ms (measured, release build, `Thresholds::flips`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Field {
    offset: u8,
    width: u16,
}

impl Field {
    /// The whole word.
    pub const FULL: Self = Self { offset: 0, width: 256 };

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
        Some(Self { offset, width })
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

    /// First bit.
    pub const fn offset(self) -> u8 {
        self.offset
    }

    /// Number of bits.
    pub const fn width(self) -> u16 {
        self.width
    }

    /// The mask selecting this field in place.
    pub fn mask(self) -> U256 {
        let ones = if self.width == 256 {
            U256::MAX
        } else {
            (U256::from(1) << self.width) - U256::from(1)
        };
        ones << self.offset
    }

    /// The largest value the field holds.
    pub fn max(self) -> U256 {
        self.mask() >> self.offset
    }

    /// This field of `word`, shifted down to bit zero.
    pub fn read(self, word: U256) -> U256 {
        if self.width == 256 { word } else { (word & self.mask()) >> self.offset }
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
    /// Base fee of the next block.
    BaseFee,
    /// Most gas one transaction of the next block can use.
    TxGasLimit,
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

/// What a user condition reads: a key, and for storage, one field of the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subject {
    /// Account balance.
    Balance(Address),
    /// Account nonce.
    Nonce(Address),
    /// One field of a storage slot.
    Storage(StorageSlot, Field),
    /// Timestamp of the next block, in milliseconds.
    Timestamp,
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
            Self::Timestamp => Key::Timestamp,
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

/// `subject op value` must hold when the transaction is included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cond {
    /// What is read.
    pub subject: Subject,
    /// How it is compared.
    pub op: Op,
    /// The right-hand side, in the units of the subject's field.
    pub value: U256,
}

/// What a comparison reduces to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// It holds for every value, or for none.
    Constant(bool),
    /// It depends on the value.
    Test(Test),
}

impl Cond {
    /// The comparison in normal form. It is constant when the value read, which lies between
    /// zero and its field's maximum, cannot change its result.
    pub fn form(&self) -> Form {
        let v = self.value;
        let max = self.subject.field().max();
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

    /// The predicates this condition stands for, or `None` if it can never hold.
    ///
    /// A condition that holds for every value stands for no predicate. An equality on a value
    /// that only grows (time, block number) stands for `>=` and `<=`: a growing value can jump
    /// over the expected one, which an equality test never sees flip, while the upper bound
    /// flips when the value passes it, so the transaction expires on time.
    pub fn predicates(&self) -> Option<impl Iterator<Item = Predicate> + use<>> {
        let (key, field) = (self.subject.key(), self.subject.field());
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
        Some(tests.into_iter().flatten().map(move |test| Predicate { key, field, test }))
    }
}

/// A comparison in normal form. Ordered tests share one threshold form, so a change of the
/// value from `a` to `b` flips exactly the ordered tests whose threshold is in `(min, max]`, and
/// the equality tests on `a` or `b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

/// A condition in the form the pool stores: one field of one value, and a test on it that
/// depends on the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Predicate {
    /// The value read.
    pub key: Key,
    /// The part of the value read.
    pub field: Field,
    /// The test.
    pub test: Test,
}

impl Predicate {
    /// Whether the predicate holds when its key has value `value`.
    pub fn holds(&self, value: U256) -> bool {
        self.test.holds(self.field.read(value))
    }

    /// Whether the predicate fails at `value` and can never hold again: its key only grows and
    /// the test needs a lower value.
    pub fn expired(&self, value: U256) -> bool {
        self.key.is_monotone() && self.test.fails_from(self.field.read(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_from_mask_accepts_one_run_of_whole_bytes_only() {
        assert_eq!(Field::from_mask(U256::MAX), Some(Field::FULL));
        assert_eq!(Field::from_mask(U256::from(0xff00)), Field::new(8, 8));
        assert_eq!(Field::from_mask(U256::from(0xff00ff)), None);
        assert_eq!(Field::from_mask(U256::ZERO), None);
        assert_eq!(Field::from_mask(U256::MAX << 248), Field::new(248, 8));
        assert_eq!(Field::from_mask(U256::from(0xf0)), None);
        assert_eq!(Field::from_mask(U256::MAX << 255), None);
    }

    #[test]
    fn field_reads_its_bits() {
        let field = Field::new(8, 8).unwrap();
        assert_eq!(field.read(U256::from(0xabcd)), U256::from(0xab));
        assert_eq!(Field::FULL.read(U256::MAX), U256::MAX);
    }

    #[test]
    fn normal_form_is_constant_exactly_when_the_field_decides() {
        let subject = Subject::Storage(
            StorageSlot { address: Address::ZERO, slot: U256::ZERO },
            Field::new(8, 8).unwrap(),
        );
        let ops = [Op::Lt, Op::Le, Op::Eq, Op::Ne, Op::Gt, Op::Ge];
        for op in ops {
            for value in [0u64, 1, 254, 255, 256, 1_000].map(U256::from) {
                let form = Cond { subject, op, value }.form();
                let truths: Vec<bool> = (0..=255u64)
                    .map(U256::from)
                    .map(|x| match op {
                        Op::Lt => x < value,
                        Op::Le => x <= value,
                        Op::Eq => x == value,
                        Op::Ne => x != value,
                        Op::Gt => x > value,
                        Op::Ge => x >= value,
                    })
                    .collect();
                let expected = if truths.iter().all(|holds| *holds) {
                    Form::Constant(true)
                } else if truths.iter().all(|holds| !*holds) {
                    Form::Constant(false)
                } else {
                    let Form::Test(test) = form else { panic!("{op:?} {value} is not constant") };
                    for (x, holds) in truths.iter().enumerate() {
                        assert_eq!(test.holds(U256::from(x)), *holds, "{op:?} {value} at {x}");
                    }
                    continue;
                };
                assert_eq!(form, expected, "{op:?} {value}");
            }
        }
    }

    #[test]
    fn normal_form_matches_operator() {
        let values =
            [U256::ZERO, U256::from(1), U256::from(5), U256::MAX - U256::from(1), U256::MAX];
        let ops = [Op::Lt, Op::Le, Op::Eq, Op::Ne, Op::Gt, Op::Ge];
        for op in ops {
            for value in values {
                let form = Cond { subject: Subject::Number, op, value }.form();
                for x in values {
                    let expected = match op {
                        Op::Lt => x < value,
                        Op::Le => x <= value,
                        Op::Eq => x == value,
                        Op::Ne => x != value,
                        Op::Gt => x > value,
                        Op::Ge => x >= value,
                    };
                    let holds = match form {
                        Form::Constant(holds) => holds,
                        Form::Test(test) => test.holds(x),
                    };
                    assert_eq!(holds, expected, "{op:?} {value} at {x}");
                }
            }
        }
    }
}
