//! Precompile dispatch for state overrides that replace an account's code.

use alloy_primitives::{Address, map::AddressSet};
use alloy_rpc_types_eth::state::StateOverride;
use evm2::{
    EvmTypes, Inspector, InspectorConfig,
    interpreter::{Interpreter, Message, MessageResult},
};

/// Addresses whose code a request's state overrides replace.
///
/// A `code` override on a precompile address replaces the precompile, as the execution-apis
/// state override schema specifies. The override only writes the code into the call's database,
/// but native dispatch takes precedence over the resolved account code. Mask only the
/// native lookup, preserving the execution address and any precompile moves.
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

    /// Whether this request needs a dispatch override.
    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty()
    }

    /// Selects a non-native dispatch key after all precompile moves have been applied.
    /// EVM2 has already resolved the bytecode; only native dispatch reads `call_target`.
    pub fn dispatch_target(
        &self,
        target: Address,
        installed: impl Fn(&Address) -> bool,
    ) -> Address {
        if !self.addresses.contains(&target) || !installed(&target) {
            return target;
        }
        let mut key = Address::ZERO;
        while installed(&key) {
            for byte in key.as_mut_slice().iter_mut().rev() {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }
        key
    }
}

impl<T: EvmTypes> Inspector<T> for CodeOverriddenPrecompiles {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::without_steps()
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        let precompiles = interp.host().precompiles();
        message.call_target =
            self.dispatch_target(message.call_target, |addr| precompiles.contains(addr));
        None
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{TxLegacy, transaction::Recovered};
    use alloy_primitives::{Bytes, TxKind, address};
    use alloy_rpc_types_eth::state::AccountOverride;
    use evm2::{
        AccountInfo, BaseEvmTypes, Evm, Precompiles, SpecId,
        bytecode::Bytecode,
        env::BlockEnvExt,
        ethereum::{TxEnvelope, ethereum_tx_registry},
        evm::InMemoryDB,
    };

    use super::*;

    const ECRECOVER: Address = address!("0x0000000000000000000000000000000000000001");
    const SHA256: Address = address!("0x0000000000000000000000000000000000000002");
    const IDENTITY: Address = address!("0x0000000000000000000000000000000000000004");
    const DYNAMIC: Address = address!("0x00000000000000000000000000000000000000ab");
    const OTHER_DYNAMIC: Address = address!("0x00000000000000000000000000000000000000cd");

    fn installed(address: &Address) -> bool {
        [ECRECOVER, SHA256, IDENTITY, DYNAMIC, OTHER_DYNAMIC].contains(address)
    }

    fn overrides(entries: impl IntoIterator<Item = (Address, AccountOverride)>) -> StateOverride {
        entries.into_iter().collect()
    }

    fn code(code: &'static [u8]) -> AccountOverride {
        AccountOverride { code: Some(Bytes::from_static(code)), ..Default::default() }
    }

    #[test]
    fn override_bytecode_executes_instead_of_identity() {
        // Return the executing account's address rather than echoing the empty input.
        let code = Bytes::from_static(&[0x30, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &IDENTITY,
            AccountInfo::default().with_code(Bytecode::new_raw(code.clone())),
        );
        let spec = SpecId::OSAKA;
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            BlockEnvExt::default(),
            ethereum_tx_registry(spec),
            db,
            Precompiles::base(spec),
        );
        let state =
            overrides([(IDENTITY, AccountOverride { code: Some(code), ..Default::default() })]);
        evm.set_inspector(CodeOverriddenPrecompiles::new(Some(&state)));
        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                to: TxKind::Call(IDENTITY),
                gas_limit: 100_000,
                ..Default::default()
            }),
            Address::repeat_byte(0xaa),
        );
        let result = evm.transact(&tx).unwrap().detach().result;
        assert!(result.status);
        assert_eq!(result.output.as_ref(), IDENTITY.into_word().as_slice());
    }

    #[test]
    fn code_overrides_remove_only_their_precompiles() {
        let state = overrides([
            (IDENTITY, code(&[0x00])),
            (DYNAMIC, code(&[])),
            (SHA256, AccountOverride { balance: Some(Default::default()), ..Default::default() }),
        ]);
        let mask = CodeOverriddenPrecompiles::new(Some(&state));
        for address in [IDENTITY, DYNAMIC] {
            assert!(!installed(&mask.dispatch_target(address, installed)));
        }
        for address in [SHA256, ECRECOVER, OTHER_DYNAMIC] {
            assert_eq!(mask.dispatch_target(address, installed), address);
        }
    }

    #[test]
    fn missing_or_code_free_overrides_keep_all_precompiles() {
        let balance_only =
            overrides([(IDENTITY, AccountOverride { nonce: Some(1), ..Default::default() })]);
        for state in [None, Some(&balance_only)] {
            let mask = CodeOverriddenPrecompiles::new(state);
            for address in [ECRECOVER, SHA256, IDENTITY, DYNAMIC, OTHER_DYNAMIC] {
                assert_eq!(mask.dispatch_target(address, installed), address);
            }
        }
    }

    #[test]
    fn moved_precompile_survives_a_code_override_at_its_source() {
        let destination = address!("0x0000000000000000000000000000000000000100");
        let mask = CodeOverriddenPrecompiles::new(Some(&overrides([(IDENTITY, code(&[0x00]))])));
        let moved = |address: &Address| *address == destination;
        assert_eq!(mask.dispatch_target(IDENTITY, moved), IDENTITY);
        assert_eq!(mask.dispatch_target(destination, moved), destination);
    }
}
