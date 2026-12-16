//! Dynamic lookup for Beryl-native precompiles.

use alloy_evm::precompiles::{DynPrecompile, PrecompileLookup, PrecompilesMap};
use alloy_primitives::Address;
use base_common_genesis::BaseUpgrade;

use crate::{
    B20AssetPrecompile, B20StablecoinPrecompile, B20Variant, NoopPrecompileCallObserver,
    PrecompileCallObserver,
};

/// Dynamic precompile lookup installed for Beryl and later forks.
#[derive(Debug, Default, Clone, Copy)]
pub struct BerylLookup;

impl BerylLookup {
    /// Installs the Beryl dynamic precompile lookup into `precompiles` for `upgrade`.
    pub fn install(precompiles: &mut PrecompilesMap, upgrade: BaseUpgrade) {
        Self::install_with_observer(precompiles, upgrade, NoopPrecompileCallObserver);
    }

    /// Installs the Beryl dynamic precompile lookup with an observer into `precompiles` for
    /// `upgrade`.
    pub fn install_with_observer<O>(
        precompiles: &mut PrecompilesMap,
        upgrade: BaseUpgrade,
        observer: O,
    ) where
        O: PrecompileCallObserver,
    {
        precompiles.set_precompile_lookup(BerylLookupWithObserver::new(observer, upgrade));
    }

    /// Returns an observed B-20 variant precompile for `address` at `upgrade`, if it encodes one.
    ///
    /// The active version is resolved inside the token's dispatcher from `upgrade`; the lookup
    /// only forwards the fork.
    pub fn lookup_with_observer<O>(
        address: &Address,
        upgrade: BaseUpgrade,
        observer: O,
    ) -> Option<DynPrecompile>
    where
        O: PrecompileCallObserver,
    {
        match B20Variant::from_address(*address)? {
            B20Variant::Stablecoin => {
                Some(B20StablecoinPrecompile::create_precompile_with_observer(
                    *address, upgrade, observer,
                ))
            }
            B20Variant::Asset => Some(B20AssetPrecompile::create_precompile_with_observer(
                *address, upgrade, observer,
            )),
        }
    }
}

/// Dynamic Beryl precompile lookup with an observer.
#[derive(Debug, Clone)]
pub struct BerylLookupWithObserver<O> {
    observer: O,
    upgrade: BaseUpgrade,
}

impl<O> BerylLookupWithObserver<O> {
    /// Creates a Beryl dynamic precompile lookup with `observer` for `upgrade`.
    pub const fn new(observer: O, upgrade: BaseUpgrade) -> Self {
        Self { observer, upgrade }
    }
}

impl<O> PrecompileLookup for BerylLookupWithObserver<O>
where
    O: PrecompileCallObserver,
{
    #[inline]
    fn lookup(&self, address: &Address) -> Option<DynPrecompile> {
        match B20Variant::from_address(*address)? {
            B20Variant::Stablecoin => {
                Some(B20StablecoinPrecompile::create_dynamic_precompile_with_observer(
                    self.upgrade,
                    self.observer.clone(),
                ))
            }
            B20Variant::Asset => Some(B20AssetPrecompile::create_dynamic_precompile_with_observer(
                self.upgrade,
                self.observer.clone(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_evm::precompiles::{Precompile, PrecompileLookup};
    use alloy_primitives::Address;
    use base_common_genesis::BaseUpgrade;
    use revm::precompile::PrecompileId;

    use crate::{
        B20AssetPrecompile, B20StablecoinPrecompile, B20Variant, BerylLookupWithObserver,
        NoopPrecompileCallObserver,
    };

    #[test]
    fn lookup_uses_static_precompile_ids() {
        let lookup = BerylLookupWithObserver::new(NoopPrecompileCallObserver, BaseUpgrade::Denim);
        let stable = B20Variant::Stablecoin
            .compute_address_from_hash(alloy_primitives::B256::repeat_byte(0x11))
            .0;
        let asset = B20Variant::Asset
            .compute_address_from_hash(alloy_primitives::B256::repeat_byte(0x22))
            .0;
        assert_eq!(
            lookup.lookup(&stable).unwrap().precompile_id(),
            &PrecompileId::Custom(B20StablecoinPrecompile::ID.into()),
        );
        assert_eq!(
            lookup.lookup(&asset).unwrap().precompile_id(),
            &PrecompileId::Custom(B20AssetPrecompile::ID.into()),
        );
        assert!(lookup.lookup(&Address::ZERO).is_none());
    }
}
