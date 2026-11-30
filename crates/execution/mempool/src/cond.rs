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

/// A contiguous run of bits inside a 256-bit word, read as an unsigned number.
///
/// Storage conditions compare one field of a slot. Masks are limited to one run of bits so that
/// a slot carries few distinct fields, and so the cost of a write to it stays bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Field {
    offset: u8,
    width: u16,
}

impl Field {
    /// The whole word.
    pub const FULL: Self = Self { offset: 0, width: 256 };

    /// The `width` bits starting at bit `offset`, or `None` if they do not fit in a word.
    pub const fn new(offset: u8, width: u16) -> Option<Self> {
        if width == 0 || offset as u16 + width > 256 {
            return None;
        }
        Some(Self { offset, width })
    }

    /// The field selected by `mask`, or `None` if its set bits are not one contiguous run.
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

/// What a condition reads: a key, and for storage, one field of the slot.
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
    /// Base fee of the next block. Set by the pool only.
    BaseFee,
    /// Most gas one transaction of the next block can use. Set by the pool only.
    TxGasLimit,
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
            Self::BaseFee => Key::BaseFee,
            Self::TxGasLimit => Key::TxGasLimit,
        }
    }

    /// The part of the value read.
    pub const fn field(self) -> Field {
        match self {
            Self::Storage(_, field) => field,
            _ => Field::FULL,
        }
    }

    /// Whether only the pool may put conditions on this subject.
    pub const fn is_pool_owned(self) -> bool {
        matches!(self, Self::BaseFee | Self::TxGasLimit)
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

impl Cond {
    /// The comparison in normal form.
    pub fn test(&self) -> Test {
        let v = self.value;
        match self.op {
            Op::Lt if v.is_zero() => Test::Always(false),
            Op::Lt => Test::Below(v),
            Op::Le if v == U256::MAX => Test::Always(true),
            Op::Le => Test::Below(v + U256::from(1)),
            Op::Gt if v == U256::MAX => Test::Always(false),
            Op::Gt => Test::NotBelow(v + U256::from(1)),
            Op::Ge if v.is_zero() => Test::Always(true),
            Op::Ge => Test::NotBelow(v),
            Op::Eq => Test::Equal(v),
            Op::Ne => Test::NotEqual(v),
        }
    }

    /// Rewrites each equality on a value that only grows (time, block number) as `>=` and `<=`.
    ///
    /// A growing value can jump over the expected one, which an equality test never sees flip;
    /// the upper bound flips when the value passes it, so the transaction expires on time.
    pub fn split_monotone_equalities(conds: Vec<Self>) -> Vec<Self> {
        if !conds.iter().any(|cond| cond.op == Op::Eq && cond.subject.key().is_monotone()) {
            return conds;
        }
        let mut split = Vec::with_capacity(conds.len() + 1);
        for cond in conds {
            if cond.op == Op::Eq && cond.subject.key().is_monotone() {
                split.push(Self { op: Op::Ge, ..cond });
                split.push(Self { op: Op::Le, ..cond });
            } else {
                split.push(cond);
            }
        }
        split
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
    /// Holds or fails for every value.
    Always(bool),
}

impl Test {
    /// Whether the test holds for `x`.
    pub fn holds(self, x: U256) -> bool {
        match self {
            Self::Below(t) => x < t,
            Self::NotBelow(t) => x >= t,
            Self::Equal(v) => x == v,
            Self::NotEqual(v) => x != v,
            Self::Always(holds) => holds,
        }
    }

    /// Whether the test fails for `x` and for every larger value.
    pub fn fails_from(self, x: U256) -> bool {
        match self {
            Self::Below(t) => x >= t,
            Self::Equal(v) => x > v,
            Self::Always(holds) => !holds,
            Self::NotBelow(_) | Self::NotEqual(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_from_mask_accepts_one_run_only() {
        assert_eq!(Field::from_mask(U256::MAX), Some(Field::FULL));
        assert_eq!(Field::from_mask(U256::from(0xff00)), Field::new(8, 8));
        assert_eq!(Field::from_mask(U256::from(0xf0f0)), None);
        assert_eq!(Field::from_mask(U256::ZERO), None);
        assert_eq!(Field::from_mask(U256::MAX << 255), Field::new(255, 1));
    }

    #[test]
    fn field_reads_its_bits() {
        let field = Field::new(8, 8).unwrap();
        assert_eq!(field.read(U256::from(0xabcd)), U256::from(0xab));
        assert_eq!(Field::FULL.read(U256::MAX), U256::MAX);
    }

    #[test]
    fn normal_form_matches_operator() {
        let values =
            [U256::ZERO, U256::from(1), U256::from(5), U256::MAX - U256::from(1), U256::MAX];
        let ops = [Op::Lt, Op::Le, Op::Eq, Op::Ne, Op::Gt, Op::Ge];
        for op in ops {
            for value in values {
                let test = Cond { subject: Subject::Number, op, value }.test();
                for x in values {
                    let expected = match op {
                        Op::Lt => x < value,
                        Op::Le => x <= value,
                        Op::Eq => x == value,
                        Op::Ne => x != value,
                        Op::Gt => x > value,
                        Op::Ge => x >= value,
                    };
                    assert_eq!(test.holds(x), expected, "{op:?} {value} at {x}");
                }
            }
        }
    }
}
