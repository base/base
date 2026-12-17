//! Native Base dispatch alongside the static Ethereum precompile table.
use alloc::{sync::Arc, vec::Vec};
use core::fmt;

use alloy_primitives::{Address, map::AddressMap};
use evm2::{
    Evm, EvmTypes, Precompiles,
    evm::PrewarmSet,
    interpreter::{GasTracker, Message},
    precompile::PrecompileProvider,
    precompiles::{MovePrecompileError, PrecompileId, PrecompileResult},
};

/// Native precompile implementation bound to its upgrade and observer.
pub type NativeCall<T> =
    dyn Fn(&mut Evm<'_, T>, &Message<T>, &mut GasTracker) -> PrecompileResult + Send + Sync;
/// A stateful callable with a tracing identifier.
#[derive(Clone)]
pub struct DynPrecompile<T: EvmTypes> {
    id: PrecompileId,
    run: Arc<NativeCall<T>>,
}
impl<T: EvmTypes> fmt::Debug for DynPrecompile<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynPrecompile").field("id", &self.id).finish_non_exhaustive()
    }
}
impl<T: EvmTypes> DynPrecompile<T> {
    /// Captures per-network native precompile configuration.
    pub fn new_stateful(
        id: PrecompileId,
        run: impl Fn(&mut Evm<'_, T>, &Message<T>, &mut GasTracker) -> PrecompileResult
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self { id, run: Arc::new(run) }
    }
}
/// Resolves dynamically addressed native tokens.
pub trait PrecompileLookup<T: EvmTypes>: Send + Sync {
    /// Returns the native entry point for an address in the token namespace.
    fn lookup(&self, address: &Address) -> Option<DynPrecompile<T>>;
}
/// Installed Base provider. Relocations change dispatch but not transaction warmth.
#[derive(Clone)]
pub struct PrecompilesMap<T: EvmTypes> {
    stock: Precompiles<T>,
    native: AddressMap<DynPrecompile<T>>,
    lookup: Option<Arc<dyn PrecompileLookup<T>>>,
    relocated: AddressMap<Option<Address>>,
}
impl<T: EvmTypes> fmt::Debug for PrecompilesMap<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrecompilesMap")
            .field("addresses", &self.addresses())
            .finish_non_exhaustive()
    }
}
impl<T: EvmTypes> PrecompilesMap<T> {
    /// Starts with a fork-specific static table.
    pub fn from_static(stock: Precompiles<T>) -> Self {
        Self { stock, native: Default::default(), lookup: None, relocated: Default::default() }
    }
    /// Registers fixed-address native contracts.
    pub fn extend_precompiles(
        &mut self,
        entries: impl IntoIterator<Item = (Address, DynPrecompile<T>)>,
    ) {
        self.native.extend(entries);
    }
    /// Registers a dynamic namespace.
    pub fn set_precompile_lookup(&mut self, lookup: impl PrecompileLookup<T> + 'static) {
        self.lookup = Some(Arc::new(lookup));
    }
    fn original(&self, address: &Address) -> Option<Address> {
        self.relocated.get(address).copied().unwrap_or(Some(*address))
    }
    /// Returns the installed tracing identifier at a call target.
    pub fn get(&self, address: &Address) -> Option<PrecompileId> {
        let addr = self.original(address)?;
        if let Some(p) = self.stock.as_map().get(&addr) {
            return Some(p.id().clone());
        }
        if let Some(p) = self.native.get(&addr) {
            return Some(p.id.clone());
        }
        Some(self.lookup.as_ref()?.lookup(&addr)?.id)
    }
}
impl<T: EvmTypes> PrecompileProvider<T> for PrecompilesMap<T> {
    fn addresses(&self) -> Vec<Address> {
        self.stock
            .as_map()
            .addresses()
            .chain(self.native.keys().copied())
            .filter(|a| !self.relocated.contains_key(a))
            .chain(self.relocated.iter().filter_map(|(a, v)| v.map(|_| *a)))
            .collect()
    }
    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.stock.warm_addresses(warm);
        for address in self.native.keys() {
            warm.warm(address);
        }
    }
    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.addresses().into_iter().filter_map(|a| Some((a, self.get(&a)?))).collect()
    }
    fn contains(&self, address: &Address) -> bool {
        self.get(address).is_some()
    }
    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        let mut changes = Vec::new();
        for &(src, dest) in moves {
            if src == dest {
                continue;
            }
            if !self.contains(&src) {
                return Err(MovePrecompileError::NotAPrecompile(src));
            }
            changes.push((src, dest, self.original(&src)));
        }
        for &(src, _, _) in &changes {
            self.relocated.insert(src, None);
        }
        for (_, dest, original) in changes {
            self.relocated.insert(dest, original);
        }
        Ok(())
    }
    fn execute(
        &mut self,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Option<PrecompileResult> {
        let address = self.original(&message.call_target)?;
        if address == message.call_target {
            if let Some(result) = self.stock.execute(evm, message, gas) {
                return Some(result);
            }
        } else if let Some(p) = self.stock.as_map().get(&address) {
            return Some((p.run())(evm, message, gas));
        }
        if let Some(p) = self.native.get(&address) {
            return Some((p.run)(evm, message, gas));
        }
        let p = self.lookup.as_ref()?.lookup(&address)?;
        Some((p.run)(evm, message, gas))
    }
}
