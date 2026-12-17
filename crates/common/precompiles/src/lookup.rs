//! Dynamic lookup for Beryl-native precompiles.

use alloy_primitives::Address;
use base_common_genesis::BaseUpgrade;

use crate::{
    B20AssetPrecompile, B20StablecoinPrecompile, B20Variant, DynPrecompile,
    NoopPrecompileCallObserver, PrecompileCallObserver, PrecompileLookup, PrecompilesMap,
};

/// Dynamic precompile lookup installed for Beryl and later forks.
#[derive(Debug, Default, Clone, Copy)]
pub struct BerylLookup;

impl BerylLookup {
    /// Installs the Beryl dynamic precompile lookup into `precompiles` for `upgrade`.
    pub fn install<T: evm2::EvmTypes>(precompiles: &mut PrecompilesMap<T>, upgrade: BaseUpgrade) {
        Self::install_with_observer(precompiles, upgrade, NoopPrecompileCallObserver);
    }

    /// Installs the Beryl dynamic precompile lookup with an observer into `precompiles` for
    /// `upgrade`.
    pub fn install_with_observer<T: evm2::EvmTypes, O>(
        precompiles: &mut PrecompilesMap<T>,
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
    pub fn lookup_with_observer<T: evm2::EvmTypes, O>(
        address: &Address,
        upgrade: BaseUpgrade,
        observer: O,
    ) -> Option<DynPrecompile<T>>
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

impl<T: evm2::EvmTypes, O> PrecompileLookup<T> for BerylLookupWithObserver<O>
where
    O: PrecompileCallObserver,
{
    fn lookup(&self, address: &Address) -> Option<DynPrecompile<T>> {
        BerylLookup::lookup_with_observer(address, self.upgrade, self.observer.clone())
    }
}
