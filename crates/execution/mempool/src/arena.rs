//! Dense storage with stable small ids, so indexes hold `u32`s instead of hashes or pointers.

/// Id of a pooled transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(pub u32);

/// Id of a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LaneIdx(pub u32);

/// Id of a tracked account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountIdx(pub u32);

/// A vector of optional values with a free list. Ids are reused after removal, so an index
/// must drop an id when its value is removed; `Pool::audit` checks that every index does.
#[derive(Debug, Clone)]
pub struct Arena<V> {
    slots: Vec<Option<V>>,
    free: Vec<u32>,
    len: usize,
}

impl<V> Default for Arena<V> {
    fn default() -> Self {
        Self { slots: Vec::new(), free: Vec::new(), len: 0 }
    }
}

impl<V> Arena<V> {
    /// Stores `value` and returns its id.
    pub fn insert(&mut self, value: V) -> u32 {
        self.len += 1;
        if let Some(id) = self.free.pop() {
            self.slots[id as usize] = Some(value);
            return id;
        }
        let id = u32::try_from(self.slots.len()).expect("arena holds fewer than 2^32 values");
        self.slots.push(Some(value));
        id
    }

    /// Removes and returns the value of `id`.
    pub fn remove(&mut self, id: u32) -> Option<V> {
        let value = self.slots.get_mut(id as usize)?.take()?;
        self.free.push(id);
        self.len -= 1;
        Some(value)
    }

    /// The value of `id`.
    pub fn get(&self, id: u32) -> Option<&V> {
        self.slots.get(id as usize)?.as_ref()
    }

    /// The value of `id`, mutably.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut V> {
        self.slots.get_mut(id as usize)?.as_mut()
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
    pub fn iter(&self) -> impl Iterator<Item = (u32, &V)> {
        self.slots.iter().enumerate().filter_map(|(id, slot)| Some((id as u32, slot.as_ref()?)))
    }

    /// Every value, mutably.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.slots.iter_mut().flatten()
    }
}

impl<V> core::ops::Index<u32> for Arena<V> {
    type Output = V;

    fn index(&self, id: u32) -> &V {
        self.get(id).expect("live arena id")
    }
}

impl<V> core::ops::IndexMut<u32> for Arena<V> {
    fn index_mut(&mut self, id: u32) -> &mut V {
        self.get_mut(id).expect("live arena id")
    }
}
