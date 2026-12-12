//! Precompile dispatch for state overrides that replace an account's code.

use alloy_evm::precompiles::PrecompilesMap;
use alloy_primitives::{Address, map::AddressSet};
use alloy_rpc_types_eth::state::StateOverride;

/// Addresses whose code a request's state overrides replace.
///
/// A `code` override on a precompile address replaces the precompile, as the execution-apis
/// state override schema specifies. The override only writes the code into the call's database,
/// while the EVM dispatches calls to its precompiles before loading account code, so the
/// precompile has to be removed for the override code to run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeOverriddenPrecompiles {
    /// Addresses with a `code` override.
    addresses: AddressSet,
}

impl CodeOverriddenPrecompiles {
    /// Collects the addresses with a `code` override from `state_overrides`.
    pub fn new(state_overrides: Option<&StateOverride>) -> Self {
        let addresses = state_overrides
            .into_iter()
            .flatten()
            .filter(|(_, account)| account.code.is_some())
            .map(|(address, _)| *address)
            .collect();
        Self { addresses }
    }

    /// Removes the precompiles at the collected addresses from `precompiles`, including those
    /// resolved by its dynamic lookup.
    ///
    /// Apply this after `movePrecompileToAddress` moves, so a moved precompile is taken from the
    /// native set before the source's code override masks it.
    pub fn disable(self, precompiles: &mut PrecompilesMap) {
        if self.addresses.is_empty() {
            return;
        }
        let installed: Vec<Address> = precompiles
            .addresses()
            .filter(|address| self.addresses.contains(*address))
            .copied()
            .collect();
        for address in &installed {
            precompiles.apply_precompile(address, |_| None);
        }
        let masked = self.addresses;
        precompiles.map_precompile_lookup(move |address, previous| {
            if masked.contains(address) { None } else { previous?.lookup(address) }
        });
    }
}

#[cfg(test)]
mod tests {
    use alloy_evm::precompiles::{DynPrecompile, PrecompileInput};
    use alloy_primitives::{Bytes, address};
    use alloy_rpc_types_eth::state::AccountOverride;
    use revm::precompile::{PrecompileOutput, Precompiles};

    use super::*;

    const ECRECOVER: Address = address!("0x0000000000000000000000000000000000000001");
    const SHA256: Address = address!("0x0000000000000000000000000000000000000002");
    const IDENTITY: Address = address!("0x0000000000000000000000000000000000000004");
    const DYNAMIC: Address = address!("0x00000000000000000000000000000000000000ab");
    const OTHER_DYNAMIC: Address = address!("0x00000000000000000000000000000000000000cd");

    fn precompiles() -> PrecompilesMap {
        let mut map = PrecompilesMap::from_static(Precompiles::berlin());
        map.set_precompile_lookup(|address: &Address| {
            [DYNAMIC, OTHER_DYNAMIC].contains(address).then(|| {
                DynPrecompile::from(|input: PrecompileInput<'_>| {
                    Ok(PrecompileOutput::new(0, Bytes::new(), input.reservoir))
                })
            })
        });
        map
    }

    fn overrides(entries: impl IntoIterator<Item = (Address, AccountOverride)>) -> StateOverride {
        entries.into_iter().collect()
    }

    fn code(code: &'static [u8]) -> AccountOverride {
        AccountOverride { code: Some(Bytes::from_static(code)), ..Default::default() }
    }

    #[test]
    fn code_overrides_remove_only_their_precompiles() {
        let state = overrides([
            (IDENTITY, code(&[0x00])),
            (DYNAMIC, code(&[])),
            (SHA256, AccountOverride { balance: Some(Default::default()), ..Default::default() }),
        ]);
        let mut map = precompiles();
        CodeOverriddenPrecompiles::new(Some(&state)).disable(&mut map);

        assert!(map.get(&IDENTITY).is_none(), "code override must replace the identity precompile");
        assert!(map.get(&DYNAMIC).is_none(), "code override must replace a looked-up precompile");
        assert!(!map.addresses().any(|address| *address == IDENTITY));
        assert!(map.get(&SHA256).is_some(), "a balance-only override keeps the precompile");
        assert!(map.get(&ECRECOVER).is_some(), "an address without overrides keeps the precompile");
        assert!(map.get(&OTHER_DYNAMIC).is_some(), "other looked-up precompiles stay reachable");
    }

    #[test]
    fn missing_or_code_free_overrides_keep_all_precompiles() {
        let balance_only =
            overrides([(IDENTITY, AccountOverride { nonce: Some(1), ..Default::default() })]);
        for state in [None, Some(&balance_only)] {
            let mut map = precompiles();
            CodeOverriddenPrecompiles::new(state).disable(&mut map);
            for address in [ECRECOVER, SHA256, IDENTITY, DYNAMIC, OTHER_DYNAMIC] {
                assert!(map.get(&address).is_some(), "{address} must remain a precompile");
            }
        }
    }

    #[test]
    fn moved_precompile_survives_a_code_override_at_its_source() {
        let destination = address!("0x0000000000000000000000000000000000000100");
        let mut map = precompiles();
        map.move_precompiles([(IDENTITY, destination)]).unwrap();
        CodeOverriddenPrecompiles::new(Some(&overrides([(IDENTITY, code(&[0x00]))])))
            .disable(&mut map);

        assert!(map.get(&IDENTITY).is_none());
        assert!(
            map.get(&destination).is_some(),
            "the moved precompile must stay at its destination"
        );
    }
}
