//! Dense storage with stable small ids, so indexes hold `u32`s instead of hashes or pointers.

use core::{
    marker::PhantomData,
    ops::{Index, IndexMut},
};

/// A typed index into an [`Arena`].
pub trait ArenaId: Copy {
    /// The id of slot `index`.
    fn from_index(index: u32) -> Self;

    /// The slot of this id.
    fn index(self) -> u32;
}

macro_rules! arena_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(u32);

        impl $name {
            /// The smallest id.
            pub const MIN: Self = Self(0);
            /// The largest id.
            pub const MAX: Self = Self(u32::MAX);
        }

        impl ArenaId for $name {
            fn from_index(index: u32) -> Self {
                Self(index)
            }

            fn index(self) -> u32 {
                self.0
            }
        }
    };
}

arena_id!(
    /// Id of a pooled transaction.
    EntryId
);
arena_id!(
    /// Id of a lane.
    LaneIdx
);
arena_id!(
    /// Id of a tracked account.
    AccountIdx
);

/// A vector of optional values with a free list, indexed by `I`. Ids are reused after removal,
/// so an index must drop an id when its value is removed; `Pool::audit` checks that every index
/// does.
#[derive(Debug, Clone)]
pub struct Arena<I, V> {
    slots: Vec<Option<V>>,
    free: Vec<u32>,
    len: usize,
    id: PhantomData<I>,
}

impl<I, V> Default for Arena<I, V> {
    fn default() -> Self {
        Self { slots: Vec::new(), free: Vec::new(), len: 0, id: PhantomData }
    }
}

impl<I: ArenaId, V> Arena<I, V> {
    /// Stores `value` and returns its id.
    pub fn insert(&mut self, value: V) -> I {
        self.insert_with(|_| value)
    }

    /// Stores the value `make` builds from its id, and returns the id.
    pub fn insert_with(&mut self, make: impl FnOnce(I) -> V) -> I {
        self.len += 1;
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                let index =
                    u32::try_from(self.slots.len()).expect("arena holds fewer than 2^32 values");
                self.slots.push(None);
                index
            }
        };
        let id = I::from_index(index);
        self.slots[index as usize] = Some(make(id));
        id
    }

    /// Removes and returns the value of `id`.
    pub fn remove(&mut self, id: I) -> Option<V> {
        let value = self.slots.get_mut(id.index() as usize)?.take()?;
        self.free.push(id.index());
        self.len -= 1;
        Some(value)
    }

    /// The value of `id`.
    pub fn get(&self, id: I) -> Option<&V> {
        self.slots.get(id.index() as usize)?.as_ref()
    }

    /// The value of `id`, mutably.
    pub fn get_mut(&mut self, id: I) -> Option<&mut V> {
        self.slots.get_mut(id.index() as usize)?.as_mut()
    }

    /// Number of values.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether there is no value.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every id and value.
    pub fn iter(&self) -> impl Iterator<Item = (I, &V)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| Some((I::from_index(index as u32), slot.as_ref()?)))
    }

    /// Every id.
    pub fn ids(&self) -> impl Iterator<Item = I> + '_ {
        self.iter().map(|(id, _)| id)
    }

    /// Every value, mutably.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.slots.iter_mut().flatten()
    }
}

impl<I: ArenaId, V> Index<I> for Arena<I, V> {
    type Output = V;

    fn index(&self, id: I) -> &V {
        self.get(id).expect("live arena id")
    }
}

impl<I: ArenaId, V> IndexMut<I> for Arena<I, V> {
    fn index_mut(&mut self, id: I) -> &mut V {
        self.get_mut(id).expect("live arena id")
    }
}
