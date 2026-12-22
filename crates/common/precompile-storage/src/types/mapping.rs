//! Type-safe wrapper for EVM storage mappings (hash-based key-value storage).

use core::{borrow::Borrow, marker::PhantomData};

use alloy_primitives::{Address, U256};

use crate::provider::{Layout, LayoutCtx, StorableType, StorageKey};

/// Marker type for EVM storage mappings.
#[derive(Debug, Clone)]
pub struct Mapping<K, V: StorableType> {
    _key: PhantomData<K>,
    _value: PhantomData<V>,
}

/// Type-safe access wrapper for EVM storage mappings.
#[derive(Debug)]
pub struct MappingHandler<'a, K, V: StorableType> {
    base_slot: U256,
    address: Address,
    storage: crate::StorageCtx<'a>,
    _phantom: PhantomData<(K, V)>,
}

impl<K, V: StorableType> Clone for MappingHandler<'_, K, V> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, V: StorableType> Copy for MappingHandler<'_, K, V> {}

impl<K, V: StorableType> Default for Mapping<K, V> {
    fn default() -> Self {
        Self { _key: PhantomData, _value: PhantomData }
    }
}

impl<'a, K, V: StorableType> MappingHandler<'a, K, V> {
    /// Creates a new mapping with the given base slot and contract address.
    #[inline]
    pub const fn new(base_slot: U256, address: Address, storage: crate::StorageCtx<'a>) -> Self {
        Self { base_slot, address, storage, _phantom: PhantomData }
    }

    /// Returns the base storage slot for this mapping.
    #[inline]
    pub const fn slot(&self) -> U256 {
        self.base_slot
    }

    /// Returns a handler for the given key on the stack.
    ///
    /// `key` may be any borrowed form of `K` (for example `&str` for a `String`-keyed mapping),
    /// so variable-length calldata keys need no owned copy. `Q` must derive the same slot as `K`
    /// for equal keys, which holds for every `StorageKey` implementation and its `Borrow` form.
    #[inline]
    pub fn at<Q>(&self, key: &Q) -> V::Handler<'a>
    where
        K: Borrow<Q>,
        Q: StorageKey + ?Sized,
    {
        V::handle(key.mapping_slot(self.base_slot), LayoutCtx::FULL, self.address, self.storage)
    }
}

impl<K, V> StorableType for Mapping<K, V>
where
    V: StorableType,
{
    const LAYOUT: Layout = Layout::Slots(1);
    type Handler<'a> = MappingHandler<'a, K, V>;

    fn handle<'a>(
        slot: U256,
        _ctx: LayoutCtx,
        address: Address,
        storage: crate::StorageCtx<'a>,
    ) -> Self::Handler<'a> {
        MappingHandler::new(slot, address, storage)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{borrow::ToOwned, format, string::String};

    use alloy_primitives::{Address, B256, U256, keccak256};

    use super::*;
    use crate::Handler;

    fn old_mapping_slot<K: AsRef<[u8]>>(key: K, slot: U256) -> U256 {
        let key = key.as_ref();
        let mut buf = [0u8; 64];
        buf[32 - key.len()..32].copy_from_slice(key);
        buf[32..].copy_from_slice(&slot.to_be_bytes::<32>());
        U256::from_be_bytes(keccak256(buf).0)
    }

    #[test]
    fn test_mapping_slot_encoding() {
        let key = Address::from([0x11; 20]);
        let base_slot = U256::from(42u64);

        let mut buf = [0u8; 64];
        buf[12..32].copy_from_slice(key.as_ref());
        buf[32..].copy_from_slice(&base_slot.to_be_bytes::<32>());
        let expected = U256::from_be_bytes(keccak256(buf).0);
        let computed = key.mapping_slot(base_slot);

        assert_eq!(computed, expected);
    }

    #[test]
    fn test_mapping_slot_matches_old_impl() {
        let slot = U256::from(99u64);
        let addr = Address::from([0x33; 20]);
        assert_eq!(addr.mapping_slot(slot), old_mapping_slot(addr.as_slice(), slot));

        let b256 = B256::from([0x44; 32]);
        assert_eq!(b256.mapping_slot(slot), old_mapping_slot(b256.as_slice(), slot));
    }

    #[test]
    fn test_string_mapping_slot_matches_solidity_packed_encoding() {
        let slot = U256::from(123u64);
        let key = "description".to_owned();
        let mut buf = key.as_bytes().to_vec();
        buf.extend_from_slice(&slot.to_be_bytes::<32>());

        assert_eq!(key.mapping_slot(slot), U256::from_be_bytes(keccak256(buf).0));
    }

    #[test]
    fn borrowed_string_key_uses_the_owned_mapping_slot() {
        let base_slot = U256::from(123u64);
        let (mut storage, _) = crate::hashmap::setup_storage();
        crate::StorageCtx::enter(&mut storage, |ctx| {
            let mapping = MappingHandler::<String, U256>::new(base_slot, Address::ZERO, ctx);
            for key in ["", "category", "metadata/地域"] {
                let owned = key.to_owned();
                assert_eq!(mapping.at(key).slot(), owned.mapping_slot(base_slot));
                assert_eq!(mapping.at(key).slot(), mapping.at(&owned).slot());
            }
        });
    }

    #[test]
    fn borrowed_and_owned_string_keys_share_storage() {
        let base_slot = U256::from(7u64);
        let (mut storage, _) = crate::hashmap::setup_storage();
        crate::StorageCtx::enter(&mut storage, |ctx| {
            let mapping = MappingHandler::<String, String>::new(base_slot, Address::ZERO, ctx);
            let long_key = "k".repeat(100);
            for key in ["", "category", "metadata/地域", long_key.as_str()] {
                let owned = key.to_owned();
                mapping.at(key).write(format!("borrowed:{key}")).unwrap();
                assert_eq!(mapping.at(&owned).read().unwrap(), format!("borrowed:{key}"));

                mapping.at(&owned).write(format!("owned:{key}")).unwrap();
                assert_eq!(mapping.at(key).read().unwrap(), format!("owned:{key}"));

                mapping.at(key).delete().unwrap();
                assert_eq!(mapping.at(&owned).read().unwrap(), "");
            }
        });
    }

    #[test]
    fn test_mapping_basic_properties() {
        let address = Address::from([0x10; 20]);
        let base_slot = U256::from(1u64);
        let (mut storage, _) = crate::hashmap::setup_storage();
        crate::StorageCtx::enter(&mut storage, |ctx| {
            let mapping = MappingHandler::<Address, U256>::new(base_slot, address, ctx);

            let key = Address::from([0x20; 20]);
            let slot1 = mapping.at(&key);
            let slot2 = mapping.at(&key);
            assert_eq!(slot1.slot(), slot2.slot());

            let key1 = Address::from([0x21; 20]);
            let key2 = Address::from([0x22; 20]);
            assert_ne!(mapping.at(&key1).slot(), mapping.at(&key2).slot());
        });
    }
}
