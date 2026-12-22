//! Storable type system for EVM storage.
//!
//! Re-exports core traits from [`crate::provider`] and defines `HandlerCache`.

mod array;
mod bytes_like;
mod mapping;
mod primitives;
mod slot;
mod vec;

use alloc::{borrow::ToOwned, boxed::Box, collections::BTreeMap};
use core::{borrow::Borrow, cell::RefCell};

pub use array::ArrayHandler;
pub use bytes_like::BytesLikeHandler;
pub use mapping::{Mapping, MappingHandler};
pub use slot::Slot;
pub use vec::VecHandler;

/// Cache for computed handlers with stable references.
///
/// Enables `Index` implementations on handlers by storing child handlers and
/// returning references that remain valid across insertions.
///
/// INVARIANT: Once an entry is pushed, it must never be removed or replaced.
/// `get_or_insert` returns references into heap-allocated handlers that would
/// dangle if entries were evicted.
#[derive(Debug, Default)]
pub struct HandlerCache<K, H> {
    inner: RefCell<BTreeMap<K, Box<H>>>,
}

impl<K, H> HandlerCache<K, H> {
    /// Creates a new empty handler cache.
    pub const fn new() -> Self {
        Self { inner: RefCell::new(BTreeMap::new()) }
    }
}

impl<K, H> Clone for HandlerCache<K, H> {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl<K: Ord, H> HandlerCache<K, H> {
    /// Looks up a borrowed key. Only a miss needs an owned key, which the initializer
    /// can also use to construct the handler.
    pub fn get_or_insert_borrowed<Q>(&self, key: &Q, f: impl FnOnce(&K) -> H) -> &H
    where
        K: Borrow<Q>,
        Q: Ord + ToOwned<Owned = K> + ?Sized,
    {
        let mut cache = self.inner.borrow_mut();
        if let Some(boxed) = cache.get(key) {
            // SAFETY: Entries are never removed or replaced. Inserts may move the Box, but
            // not its heap allocation, so this reference stays valid after the guard drops.
            return unsafe { &*(boxed.as_ref() as *const H) };
        }
        let boxed = cache.entry(key.to_owned()).or_insert_with_key(|owned| Box::new(f(owned)));
        // SAFETY: As on the hit path, the entry owns a stable heap allocation.
        unsafe { &*(boxed.as_ref() as *const H) }
    }
}

impl<K: Ord + Clone, H> HandlerCache<K, H> {
    /// Returns a reference to a lazily initialized handler for the given key.
    pub fn get_or_insert(&self, key: &K, f: impl FnOnce() -> H) -> &H {
        self.get_or_insert_borrowed(key, |_| f())
    }

    /// Fallible variant of [`get_or_insert`]: the initializer may return `Err`, in which
    /// case nothing is inserted and the error is propagated.
    pub fn get_or_try_insert<E>(&self, key: &K, f: impl FnOnce() -> Result<H, E>) -> Result<&H, E> {
        let mut cache = self.inner.borrow_mut();
        if let Some(boxed) = cache.get(key) {
            // SAFETY: Same as `get_or_insert` — stable boxed allocation, append-only cache.
            return Ok(unsafe { &*(boxed.as_ref() as *const H) });
        }
        cache.insert(key.clone(), Box::new(f()?));
        let boxed = cache.get(key).expect("handler cache was just populated");
        // SAFETY: See above.
        Ok(unsafe { &*(boxed.as_ref() as *const H) })
    }

    /// Returns a mutable reference to a lazily initialized handler for the given key.
    pub fn get_or_insert_mut(&mut self, key: &K, f: impl FnOnce() -> H) -> &mut H {
        // Using get_mut() requires &mut self (exclusive access) — no borrow guard needed.
        let cache = self.inner.get_mut();
        if !cache.contains_key(key) {
            cache.insert(key.clone(), Box::new(f()));
        }
        cache.get_mut(key).expect("handler cache was just populated").as_mut()
    }

    /// Fallible variant of [`get_or_insert_mut`]: the initializer may return `Err`.
    pub fn get_or_try_insert_mut<E>(
        &mut self,
        key: &K,
        f: impl FnOnce() -> Result<H, E>,
    ) -> Result<&mut H, E> {
        let cache = self.inner.get_mut();
        if !cache.contains_key(key) {
            cache.insert(key.clone(), Box::new(f()?));
        }
        Ok(cache.get_mut(key).expect("handler cache was just populated").as_mut())
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;

    #[test]
    fn owned_and_borrowed_lookups_share_handlers() {
        let cache = HandlerCache::<String, usize>::new();
        let first = cache.get_or_insert_borrowed("category", String::len);
        let other_key = String::from("symbol");
        let other = cache.get_or_insert(&other_key, || 7);

        assert_eq!(*first, 8);
        assert_eq!(*other, 7);
        assert!(core::ptr::eq(
            first,
            cache.get_or_insert(&String::from("category"), || unreachable!())
        ));
        assert!(core::ptr::eq(other, cache.get_or_insert_borrowed("symbol", |_| unreachable!())));
    }
}
