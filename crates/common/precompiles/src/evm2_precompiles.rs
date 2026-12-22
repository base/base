//! evm2 dispatch for Base native precompiles.

use alloc::{borrow::Cow, vec::Vec};

use alloy_primitives::{
    Address,
    map::{AddressMap, AddressSet},
};
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_precompile_storage::{
    Evm2PrecompileStorageProvider, IntoEvm2PrecompileResult, StorageCtx,
};
use evm2::{
    Evm, EvmTypes, PrecompileError, Precompiles, SpecId, Version,
    evm::{
        PrewarmSet,
        precompile::{PrecompileOutput, PrecompileProvider},
    },
    interpreter::{GasTracker, Message},
    precompiles::{MovePrecompileError, PrecompileId},
};

use crate::{
    ActivationAdminConfig, ActivationRegistry, ActivationRegistryStorage, B20AssetPrecompile,
    B20Factory, B20FactoryStorage, B20StablecoinPrecompile, B20Variant, NonceManager,
    NonceManagerStorage, NoopPrecompileCallObserver, PolicyRegistryPrecompile,
    PolicyRegistryStorage, PrecompileCallObserver, PrecompileCallRecorder, TxContext,
    TxContextStorage, UpgradeGatedStorageFeatures,
};

/// A Base native precompile, identified by the address it is installed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseNativePrecompile {
    /// The `B20Factory` precompile.
    B20Factory,
    /// The `PolicyRegistry` precompile.
    PolicyRegistry,
    /// The activation registry precompile.
    ActivationRegistry,
    /// The Base transaction context precompile.
    TxContext,
    /// The Base transaction 2D nonce manager precompile.
    NonceManager,
    /// A B-20 token of the given variant, resolved from its address.
    B20Token(B20Variant),
}

impl BaseNativePrecompile {
    const FIXED: [(Address, Self, BaseFeature); 5] = [
        (B20FactoryStorage::ADDRESS, Self::B20Factory, BaseFeature::TokenFactoryPrecompile),
        (PolicyRegistryStorage::ADDRESS, Self::PolicyRegistry, BaseFeature::PolicyPrecompile),
        (
            ActivationRegistryStorage::ADDRESS,
            Self::ActivationRegistry,
            BaseFeature::ActivationRegistry,
        ),
        (TxContextStorage::ADDRESS, Self::TxContext, BaseFeature::TransactionContextPrecompile),
        (NonceManagerStorage::ADDRESS, Self::NonceManager, BaseFeature::NonceManagerPrecompile),
    ];

    /// Returns the fixed-address native precompiles installed at `upgrade`.
    pub fn fixed_at(upgrade: BaseUpgrade) -> impl Iterator<Item = (Address, Self)> {
        Self::FIXED.iter().filter_map(move |&(address, native, feature)| {
            upgrade.is_feature_enabled(feature).then_some((address, native))
        })
    }

    /// Returns the precompile identifier, which matches the revm id: the precompile name for a
    /// fixed-address native precompile, and the variant name for a B-20 token.
    pub const fn id(self) -> &'static str {
        match self {
            Self::B20Factory => B20Factory::ID,
            Self::PolicyRegistry => PolicyRegistryPrecompile::ID,
            Self::ActivationRegistry => ActivationRegistry::ID,
            Self::TxContext => TxContext::ID,
            Self::NonceManager => NonceManager::ID,
            Self::B20Token(B20Variant::Stablecoin) => B20StablecoinPrecompile::ID,
            Self::B20Token(B20Variant::Asset) => B20AssetPrecompile::ID,
        }
    }
}

/// evm2 [`PrecompileProvider`] serving Base native precompiles on top of a static precompile set.
///
/// Installs the same precompiles at the same addresses as the revm
/// `BasePrecompiles::install_with_observer`:
///
/// - From **Beryl**: `B20Factory`, `PolicyRegistry`, the activation registry, and every B-20 token
///   address (resolved on lookup, like the revm dynamic lookup, so token addresses are neither
///   listed nor pre-warmed).
/// - From **Cobalt**: `TxContext` and `NonceManager`; the activation registry consults its admin
///   storage slot.
///
/// Every other address is served by the wrapped static set. Native precompiles price storage with
/// the Osaka gas schedule, matching the revm dispatch, and reject `DELEGATECALL`/`CALLCODE`.
/// Static, fixed native, and dynamic B-20 precompiles can all be relocated atomically with
/// [`PrecompileProvider::move_precompiles`]; relocations change dispatch without perturbing
/// [`PrecompileProvider::warm_addresses`]. Moving any precompile onto an occupied address replaces
/// the previous entry there, as in revm's `PrecompilesMap`.
#[derive(Debug, Clone)]
pub struct BaseEvm2Precompiles<T: EvmTypes, O = NoopPrecompileCallObserver> {
    inner: Precompiles<T>,
    upgrade: BaseUpgrade,
    activation_admin_address: Option<Address>,
    observer: O,
    /// Relocation overlay mapping a call-target address to `None` (vacated) or `Some(orig)`
    /// (dispatches the precompile originally installed at `orig`). Untouched addresses are absent.
    relocated: AddressMap<Option<Address>>,
}

impl<T: EvmTypes> BaseEvm2Precompiles<T> {
    /// Serves Base native precompiles active at `upgrade` on top of the static set `inner`.
    pub fn new(inner: Precompiles<T>, upgrade: BaseUpgrade) -> Self {
        Self {
            inner,
            upgrade,
            activation_admin_address: None,
            observer: NoopPrecompileCallObserver,
            relocated: AddressMap::default(),
        }
    }
}

impl<T: EvmTypes, O> BaseEvm2Precompiles<T, O> {
    /// The gas schedule native precompiles price storage with, independent of the active spec.
    ///
    /// The revm dispatch prices with revm's default `GasParams`, which is the Osaka schedule.
    pub const NATIVE_GAS_SPEC: SpecId = SpecId::OSAKA;

    /// Replaces the observer notified of native precompile calls.
    pub fn with_observer<P: PrecompileCallObserver>(
        self,
        observer: P,
    ) -> BaseEvm2Precompiles<T, P> {
        BaseEvm2Precompiles {
            inner: self.inner,
            upgrade: self.upgrade,
            activation_admin_address: self.activation_admin_address,
            observer,
            relocated: self.relocated,
        }
    }

    /// Sets the static activation registry admin address.
    #[must_use = "with_activation_admin_address returns a new BaseEvm2Precompiles value"]
    pub const fn with_activation_admin_address(
        mut self,
        activation_admin_address: Option<Address>,
    ) -> Self {
        self.activation_admin_address = activation_admin_address;
        self
    }

    /// Resolves `address` through the relocation overlay to the precompile's original address.
    #[inline]
    fn original(&self, address: &Address) -> Option<Address> {
        if self.relocated.is_empty() {
            return Some(*address);
        }
        self.relocated.get(address).copied().unwrap_or(Some(*address))
    }

    /// Returns the native precompile served at `address`, if any, accounting for relocations.
    ///
    /// The static set takes precedence over native precompiles if the resolved original address
    /// exists in both; the two sets are otherwise disjoint.
    pub fn native(&self, address: &Address) -> Option<BaseNativePrecompile> {
        let orig = self.original(address)?;
        if self.inner.as_map().contains(&orig) {
            return None;
        }
        self.native_outside_static(&orig)
    }

    /// Returns the precompile identifier served at `address`, if any.
    fn precompile_id(&self, address: &Address) -> Option<PrecompileId> {
        let orig = self.original(address)?;
        if let Some(precompile) = self.inner.as_map().get(&orig) {
            return Some(precompile.id().clone());
        }
        self.native_outside_static(&orig)
            .map(|native| PrecompileId::Custom(Cow::Borrowed(native.id())))
    }

    /// Returns the native precompile at `address`, ignoring the static set.
    fn native_outside_static(&self, address: &Address) -> Option<BaseNativePrecompile> {
        if let Some((_, native)) =
            BaseNativePrecompile::fixed_at(self.upgrade).find(|(fixed, _)| fixed == address)
        {
            return Some(native);
        }
        if !self.upgrade.is_feature_enabled(BaseFeature::TokenPrecompiles) {
            return None;
        }
        B20Variant::from_address(*address).map(BaseNativePrecompile::B20Token)
    }

    /// Fixed-address native precompiles not shadowed by the static set.
    fn fixed_natives(&self) -> impl Iterator<Item = (Address, BaseNativePrecompile)> + '_ {
        BaseNativePrecompile::fixed_at(self.upgrade)
            .filter(|(address, _)| !self.inner.as_map().contains(address))
    }
}

impl<T: EvmTypes, O: PrecompileCallObserver> BaseEvm2Precompiles<T, O> {
    fn run_native(
        &self,
        native: BaseNativePrecompile,
        original_address: Address,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Result<PrecompileOutput, PrecompileError> {
        let upgrade = self.upgrade;
        let observer = self.observer.clone();
        let direct_call = message.is_direct_call();
        let available_gas = gas.remaining();
        // The precompiles that dispatch through the per-call recorder pay the per-call base cost,
        // as their revm wrappers do.
        let min_gas = match native {
            BaseNativePrecompile::TxContext | BaseNativePrecompile::NonceManager => 0,
            BaseNativePrecompile::B20Factory
            | BaseNativePrecompile::PolicyRegistry
            | BaseNativePrecompile::ActivationRegistry
            | BaseNativePrecompile::B20Token(_) => {
                PrecompileCallRecorder::<O>::call_base_gas(upgrade)
            }
        };
        let calldata = if direct_call && available_gas >= min_gas {
            message.input.as_owned().map_or_else(
                || Cow::Owned(evm.message_input(message).to_vec()),
                |bytes| Cow::Borrowed(bytes.as_ref()),
            )
        } else {
            // A delegated call, or one that cannot pay the base cost, is rejected before the
            // calldata is read.
            Cow::Borrowed(&[][..])
        };
        let calldata = calldata.as_ref();
        StorageCtx::enter_direct_call(
            direct_call,
            available_gas,
            min_gas,
            || {
                Evm2PrecompileStorageProvider::new(
                    evm,
                    message,
                    gas.remaining(),
                    &Version::base(Self::NATIVE_GAS_SPEC).gas_params,
                    UpgradeGatedStorageFeatures::from_upgrade(upgrade),
                )
            },
            |ctx| match native {
                BaseNativePrecompile::B20Factory => B20FactoryStorage::new(ctx)
                    .dispatch_with_observer(ctx, calldata, upgrade, observer),
                BaseNativePrecompile::PolicyRegistry => PolicyRegistryStorage::new(ctx)
                    .dispatch_with_observer(ctx, calldata, upgrade, observer),
                BaseNativePrecompile::ActivationRegistry => ActivationRegistryStorage::new(ctx)
                    .dispatch_with_observer(
                        ctx,
                        calldata,
                        ActivationAdminConfig::new(
                            self.activation_admin_address,
                            upgrade.is_feature_enabled(BaseFeature::StatefulActivationAdmin),
                        ),
                        upgrade,
                        observer,
                    ),
                BaseNativePrecompile::TxContext => {
                    TxContextStorage::new(ctx).dispatch(ctx, calldata)
                }
                BaseNativePrecompile::NonceManager => {
                    NonceManagerStorage::new(ctx).dispatch(ctx, calldata)
                }
                BaseNativePrecompile::B20Token(B20Variant::Stablecoin) => {
                    B20StablecoinPrecompile::run(ctx, calldata, original_address, upgrade, observer)
                }
                BaseNativePrecompile::B20Token(B20Variant::Asset) => {
                    B20AssetPrecompile::run(ctx, calldata, original_address, upgrade, observer)
                }
            },
        )
        .into_evm2(gas)
    }
}

impl<T, O> PrecompileProvider<T> for BaseEvm2Precompiles<T, O>
where
    T: EvmTypes,
    O: PrecompileCallObserver,
{
    fn addresses(&self) -> Vec<Address> {
        self.inner
            .as_map()
            .addresses()
            .chain(self.fixed_natives().map(|(address, _)| address))
            .filter(|address| !self.relocated.contains_key(address))
            .chain(self.relocated.iter().filter_map(|(address, orig)| orig.map(|_| *address)))
            .collect()
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
        for (address, _) in BaseNativePrecompile::fixed_at(self.upgrade) {
            warm.warm(&address);
        }
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.addresses()
            .into_iter()
            .filter_map(|address| Some((address, self.precompile_id(&address)?)))
            .collect()
    }

    fn contains(&self, address: &Address) -> bool {
        let Some(orig) = self.original(address) else {
            return false;
        };
        self.inner.as_map().contains(&orig) || self.native_outside_static(&orig).is_some()
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        let mut seen = AddressSet::with_capacity_and_hasher(moves.len(), Default::default());
        let mut changes = Vec::with_capacity(moves.len());
        for &(src, dest) in moves {
            if src == dest {
                continue;
            }
            if !self.contains(&src) {
                return Err(MovePrecompileError::NotAPrecompile(src));
            }
            if !seen.insert(src) {
                continue;
            }
            changes.push((src, dest, self.original(&src)));
        }
        for &(src, _, _) in &changes {
            self.relocated.insert(src, None);
        }
        for (_, dest, original) in changes {
            if original == Some(dest) {
                self.relocated.remove(&dest);
            } else {
                self.relocated.insert(dest, original);
            }
        }
        Ok(())
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let orig = self.original(&message.call_target)?;
        if orig == message.call_target {
            if let Some(result) = self.inner.execute(evm, message, gas) {
                return Some(result);
            }
        } else if let Some(precompile) = self.inner.as_map().get(&orig) {
            return Some((precompile.run())(evm, message, gas));
        }
        let native = self.native_outside_static(&orig)?;
        Some(self.run_native(native, orig, evm, message, gas))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "revm")]
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    #[cfg(feature = "revm")]
    use alloy_evm::precompiles::Precompile as _;
    use alloy_primitives::{Bytes, U256, address};
    use alloy_sol_types::{SolCall, SolError, SolValue};
    use base_precompile_storage::{DelegateCallNotAllowed, Evm2JournalStorageProvider, Handler};
    use evm2::{
        BaseEvmTypes, Evm, PrecompileHalt, Precompiles, SpecId,
        bytecode::Bytecode,
        env::BlockEnv,
        evm::{AccountInfo, InMemoryDB, SystemTx},
        interpreter::MessageKind,
        registry::TxRegistry,
    };

    use super::*;
    #[cfg(feature = "revm")]
    use crate::BasePrecompiles;
    use crate::{
        ActivationFeature, B20AssetStorage, B20StablecoinStorage, B20Variant, IActivationRegistry,
        IB20, IB20Factory, INonceManager, IPolicyRegistry, ITransactionContext,
        PRECOMPILE_CALL_BASE_GAS, PrecompileCallMetric, PrecompileCallOutcome,
    };

    /// A B-20 stablecoin token address (prefix `0xb2`, discriminant at byte 10).
    const STABLECOIN_TOKEN: Address = address!("0xb200000000000000000001aaaaaaaaaaaaaaaaaa");
    /// A B-20 asset token address (prefix `0xb2`, discriminant `0x00` at byte 10).
    const ASSET_TOKEN: Address = address!("0xb200000000000000000000bbbbbbbbbbbbbbbbbb");

    fn evm() -> Evm<'static, BaseEvmTypes> {
        Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            Precompiles::base(SpecId::OSAKA),
        )
    }

    fn provider(upgrade: BaseUpgrade) -> BaseEvm2Precompiles<BaseEvmTypes> {
        BaseEvm2Precompiles::new(Precompiles::base(SpecId::OSAKA), upgrade)
    }

    /// Addresses and ids of native precompiles, without the shared static set.
    #[cfg(feature = "revm")]
    type NativeIds = BTreeSet<(Address, String)>;

    /// The native precompiles each engine (evm2, revm) installs at `upgrade`.
    #[cfg(feature = "revm")]
    fn native_ids(upgrade: BaseUpgrade) -> (NativeIds, NativeIds) {
        let statics: BTreeSet<_> =
            Precompiles::<BaseEvmTypes>::base(SpecId::OSAKA).addresses().into_iter().collect();
        let evm2 = provider(upgrade)
            .precompile_ids()
            .into_iter()
            .filter(|(address, _)| !statics.contains(address))
            .map(|(address, id)| (address, id.name().to_string()))
            .collect();
        let revm_map = BasePrecompiles::new_with_spec(upgrade).install();
        let revm_statics: BTreeSet<_> =
            BasePrecompiles::new_with_spec(upgrade).precompiles().addresses().copied().collect();
        let revm = revm_map
            .addresses()
            .filter(|address| !revm_statics.contains(*address))
            .map(|address| {
                let id = revm_map.get(address).unwrap().precompile_id().name().to_string();
                (*address, id)
            })
            .collect();
        (evm2, revm)
    }

    #[cfg(feature = "revm")]
    #[test]
    fn native_set_matches_revm_at_every_upgrade() {
        for upgrade in BaseUpgrade::EXECUTION_VARIANTS {
            let (evm2, revm) = native_ids(upgrade);
            assert_eq!(evm2, revm, "native precompiles diverge at {upgrade:?}");
            let provider = provider(upgrade);
            let tokens = upgrade.is_feature_enabled(BaseFeature::TokenPrecompiles);
            assert_eq!(provider.contains(&STABLECOIN_TOKEN), tokens, "{upgrade:?}");
            assert_eq!(
                revm_contains(upgrade, STABLECOIN_TOKEN),
                tokens,
                "revm token lookup at {upgrade:?}"
            );
            // B-20 tokens resolve on lookup but are neither listed nor pre-warmed.
            assert!(!provider.addresses().contains(&STABLECOIN_TOKEN));
            let mut warm = PrewarmSet::new();
            provider.warm_addresses(&mut warm);
            assert!(!warm.is_warm(&STABLECOIN_TOKEN));
            for (address, _) in &evm2 {
                assert!(warm.is_warm(address) && provider.contains(address), "{upgrade:?}");
            }
        }
    }

    #[cfg(feature = "revm")]
    fn revm_contains(upgrade: BaseUpgrade, address: Address) -> bool {
        BasePrecompiles::new_with_spec(upgrade).install().get(&address).is_some()
    }

    #[test]
    fn static_precompile_moved_onto_a_native_address_replaces_it() {
        let identity = address!("0x0000000000000000000000000000000000000004");
        let mut provider = provider(BaseUpgrade::Cobalt);
        provider.move_precompiles(&[(identity, TxContextStorage::ADDRESS)]).unwrap();

        assert_eq!(provider.native(&TxContextStorage::ADDRESS), None);
        let ids = provider.precompile_ids();
        let at_target: Vec<_> =
            ids.iter().filter(|(address, _)| *address == TxContextStorage::ADDRESS).collect();
        assert_eq!(at_target.len(), 1, "the moved precompile is listed once: {at_target:?}");
        assert_eq!(at_target[0].1, PrecompileId::Identity);
        assert_eq!(
            provider.addresses().iter().filter(|a| **a == TxContextStorage::ADDRESS).count(),
            1
        );

        // Calling the address runs IDENTITY, which echoes its input.
        let input = Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]);
        let message = Message::<BaseEvmTypes> {
            call_target: TxContextStorage::ADDRESS,
            input: input.clone().into(),
            gas_limit: 100_000,
            ..Default::default()
        };
        let mut gas = GasTracker::new(message.gas_limit);
        let output = provider.execute(&mut evm(), &message, &mut gas).expect("precompile").unwrap();
        assert_eq!(*output.bytes(), input);
    }

    #[test]
    fn native_precompiles_reject_delegated_calls() {
        let mut evm = evm();
        let mut provider = provider(BaseUpgrade::Cobalt);
        for target in [TxContextStorage::ADDRESS, STABLECOIN_TOKEN] {
            let message = Message::<BaseEvmTypes> {
                kind: MessageKind::DelegateCall,
                destination: Address::repeat_byte(0x11),
                call_target: target,
                input: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]).into(),
                gas_limit: 100_000,
                ..Default::default()
            };
            let mut gas = GasTracker::new(message.gas_limit);
            let result = provider.execute(&mut evm, &message, &mut gas).expect("native target");
            let Err(PrecompileError::Revert(output)) = result else {
                panic!("{target}: expected a revert, got {result:?}");
            };
            assert_eq!(output, Bytes::from(DelegateCallNotAllowed {}.abi_encode()), "{target}");
            assert_eq!(gas.spent(), 0, "{target}: the rejection is free");
        }
        assert_eq!(B20Variant::from_address(STABLECOIN_TOKEN), Some(B20Variant::Stablecoin));
    }

    /// The native precompiles that dispatch through the per-call recorder.
    const RECORDED_NATIVES: [Address; 5] = [
        ActivationRegistryStorage::ADDRESS,
        PolicyRegistryStorage::ADDRESS,
        B20FactoryStorage::ADDRESS,
        ASSET_TOKEN,
        STABLECOIN_TOKEN,
    ];

    /// From Everest a rejected DELEGATECALL or CALLCODE pays the per-call base cost, and one that
    /// cannot pay halts out of gas, as on revm. Before Everest the rejection is free.
    #[test]
    fn delegated_call_rejection_charges_call_base_gas_from_everest() {
        let mut evm = evm();
        let delegated = |target: Address, gas_limit: u64| Message::<BaseEvmTypes> {
            kind: MessageKind::DelegateCall,
            destination: Address::repeat_byte(0x11),
            call_target: target,
            input: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]).into(),
            gas_limit,
            ..Default::default()
        };
        for target in RECORDED_NATIVES {
            let message = delegated(target, 100_000);
            let mut gas = GasTracker::new(message.gas_limit);
            let result = provider(BaseUpgrade::Denim)
                .execute(&mut evm, &message, &mut gas)
                .expect("native target");
            assert!(matches!(result, Err(PrecompileError::Revert(_))), "{target}: {result:?}");
            assert_eq!(gas.spent(), 0, "{target}");

            let mut gas = GasTracker::new(message.gas_limit);
            let result = provider(BaseUpgrade::Everest)
                .execute(&mut evm, &message, &mut gas)
                .expect("native target");
            let Err(PrecompileError::Revert(output)) = result else {
                panic!("{target}: expected a revert, got {result:?}");
            };
            assert_eq!(output, Bytes::from(DelegateCallNotAllowed {}.abi_encode()), "{target}");
            assert_eq!(gas.spent(), PRECOMPILE_CALL_BASE_GAS, "{target}");

            let message = delegated(target, PRECOMPILE_CALL_BASE_GAS - 1);
            let mut gas = GasTracker::new(message.gas_limit);
            let result = provider(BaseUpgrade::Everest)
                .execute(&mut evm, &message, &mut gas)
                .expect("native target");
            assert!(
                matches!(result, Err(PrecompileError::Halt(PrecompileHalt::OutOfGas))),
                "{target}: expected OutOfGas, got {result:?}"
            );
        }
    }

    /// From Everest a call that cannot pay the per-call base cost halts out of gas before
    /// dispatch, so the recorder never runs.
    #[test]
    fn call_below_base_gas_halts_before_dispatch_from_everest() {
        let mut evm = evm();
        let sender = Address::repeat_byte(0x11);
        for target in RECORDED_NATIVES {
            let observer = RecordingObserver::default();
            let mut everest = provider(BaseUpgrade::Everest).with_observer(observer.clone());
            let (result, spent) = direct_call(
                &mut everest,
                &mut evm,
                sender,
                target,
                Vec::new(),
                PRECOMPILE_CALL_BASE_GAS - 1,
            );
            assert!(
                matches!(result, Err(PrecompileError::Halt(PrecompileHalt::OutOfGas))),
                "{target}: expected OutOfGas, got {result:?}"
            );
            assert_eq!(spent, PRECOMPILE_CALL_BASE_GAS - 1, "{target}");
            assert!(observer.calls.lock().unwrap().is_empty(), "{target}");
        }
    }

    #[derive(Debug, Clone, Default)]
    struct RecordingObserver {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl PrecompileCallObserver for RecordingObserver {
        fn record_call(&self, call: &PrecompileCallMetric, _outcome: &PrecompileCallOutcome) {
            self.calls.lock().unwrap().push(call.precompile);
        }
    }

    fn direct_call<O: PrecompileCallObserver>(
        provider: &mut BaseEvm2Precompiles<BaseEvmTypes, O>,
        evm: &mut Evm<'_, BaseEvmTypes>,
        sender: Address,
        target: Address,
        input: Vec<u8>,
        gas_limit: u64,
    ) -> (Result<PrecompileOutput, PrecompileError>, u64) {
        let message = Message::<BaseEvmTypes> {
            kind: MessageKind::Call,
            caller: sender,
            destination: target,
            call_target: target,
            input: Bytes::from(input).into(),
            gas_limit,
            ..Default::default()
        };
        let mut gas = GasTracker::new(gas_limit);
        let result = provider.execute(evm, &message, &mut gas).expect("native precompile");
        (result, gas.spent())
    }

    /// Minimal contract that forwards its calldata to `target` via `CALL` (producing a nested
    /// `MessageInput::Borrowed` frame) and returns or reverts with the callee's return data.
    fn forwarder_bytecode(target: Address) -> Bytes {
        let mut code = Vec::with_capacity(48);
        // Copy calldata to memory[0..calldatasize].
        code.extend_from_slice(&[0x36, 0x5f, 0x5f, 0x37]);
        // CALL(gas, target, value=0, argsOffset=0, argsSize=calldatasize, retOffset=0, retSize=0)
        code.extend_from_slice(&[0x5f, 0x5f, 0x36, 0x5f, 0x5f, 0x73]);
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1]);
        // Copy returndata to memory[0..returndatasize].
        code.extend_from_slice(&[0x3d, 0x5f, 0x5f, 0x3e]);
        // If call failed, jump to REVERT at PC 43 (0x2b); otherwise RETURN.
        code.extend_from_slice(&[0x15, 0x60, 0x2b, 0x57, 0x3d, 0x5f, 0xf3]);
        // JUMPDEST; RETURNDATASIZE; PUSH0; REVERT
        code.extend_from_slice(&[0x5b, 0x3d, 0x5f, 0xfd]);
        Bytes::from(code)
    }

    #[test]
    fn direct_call_dispatches_all_native_precompiles_and_charges_gas() {
        assert_eq!(B20Variant::from_address(ASSET_TOKEN), Some(B20Variant::Asset));
        let mut db = InMemoryDB::default();
        let stub =
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xfe])));
        db.insert_account_info(&STABLECOIN_TOKEN, stub.clone());
        db.insert_account_info(&ASSET_TOKEN, stub);
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            db,
            Precompiles::base(SpecId::OSAKA),
        );
        let mut provider = provider(BaseUpgrade::Cobalt);
        let sender = Address::repeat_byte(0x11);

        // 1. B20Factory
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            B20FactoryStorage::ADDRESS,
            IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode(),
            100_000,
        );
        let out = res.expect("B20Factory::isB20");
        assert!(IB20Factory::isB20Call::abi_decode_returns(out.bytes()).unwrap());
        assert!(spent > 0, "B20Factory must charge gas");

        // 2. PolicyRegistry
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            PolicyRegistryStorage::ADDRESS,
            IPolicyRegistry::policyExistsCall { policyId: 1 }.abi_encode(),
            100_000,
        );
        let out = res.expect("PolicyRegistry::policyExists");
        assert!(!IPolicyRegistry::policyExistsCall::abi_decode_returns(out.bytes()).unwrap());
        assert!(spent > 0, "PolicyRegistry must charge gas");

        // 3. ActivationRegistry
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::isActivatedCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode(),
            100_000,
        );
        let out = res.expect("ActivationRegistry::isActivated");
        assert!(!IActivationRegistry::isActivatedCall::abi_decode_returns(out.bytes()).unwrap());
        assert!(spent > 0, "ActivationRegistry must charge gas");

        // 4. TxContext (falls back to ambient tx.origin when no Base tx context is set)
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            TxContextStorage::ADDRESS,
            ITransactionContext::getTransactionSenderCall {}.abi_encode(),
            100_000,
        );
        let out = res.expect("TxContext::getTransactionSender");
        assert_eq!(
            ITransactionContext::getTransactionSenderCall::abi_decode_returns(out.bytes()).unwrap(),
            Address::ZERO
        );
        assert!(spent > 0, "TxContext must charge gas");

        // 5. NonceManager
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            NonceManagerStorage::ADDRESS,
            INonceManager::getNonceCall { account: sender, nonceKey: U256::from(1) }.abi_encode(),
            100_000,
        );
        let out = res.expect("NonceManager::getNonce");
        assert_eq!(INonceManager::getNonceCall::abi_decode_returns(out.bytes()).unwrap(), 0);
        assert!(spent > 0, "NonceManager must charge gas");

        // 6. B20Token (Stablecoin)
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            STABLECOIN_TOKEN,
            IB20::totalSupplyCall {}.abi_encode(),
            100_000,
        );
        let out = res.expect("B20Stablecoin::totalSupply");
        assert_eq!(IB20::totalSupplyCall::abi_decode_returns(out.bytes()).unwrap(), U256::ZERO);
        assert!(spent > 0, "B20Stablecoin must charge gas");

        // 7. B20Token (Asset)
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            ASSET_TOKEN,
            IB20::totalSupplyCall {}.abi_encode(),
            100_000,
        );
        let out = res.expect("B20Asset::totalSupply");
        assert_eq!(IB20::totalSupplyCall::abi_decode_returns(out.bytes()).unwrap(), U256::ZERO);
        assert!(spent > 0, "B20Asset must charge gas");

        // Insufficient gas surfaces as OutOfGas via `into_evm2`.
        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            B20FactoryStorage::ADDRESS,
            IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode(),
            1,
        );
        assert!(
            matches!(res, Err(PrecompileError::Halt(PrecompileHalt::OutOfGas))),
            "expected OutOfGas, got {res:?}"
        );
        assert_eq!(spent, 1);
    }

    #[test]
    fn nested_evm_call_frame_extracts_borrowed_input() {
        let forwarder = Address::repeat_byte(0x55);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &forwarder,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(forwarder_bytecode(B20FactoryStorage::ADDRESS))),
        );
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            db,
            provider(BaseUpgrade::Cobalt),
        );

        let calldata = Bytes::from(IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode());
        let executed = evm
            .system_call(SystemTx::new(forwarder, calldata))
            .expect("nested call must not hit DB error");
        let result = executed.result();
        assert!(result.is_success(), "nested call failed: {result:?}");
        assert!(IB20Factory::isB20Call::abi_decode_returns(&result.output).unwrap());
        assert!(result.tx_gas_used() > 0);
    }

    #[test]
    fn observer_receives_native_precompile_calls() {
        let observer = RecordingObserver::default();
        let mut provider = provider(BaseUpgrade::Cobalt).with_observer(observer.clone());
        let mut evm = evm();
        let sender = Address::repeat_byte(0x11);

        let (res, _) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            B20FactoryStorage::ADDRESS,
            IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode(),
            100_000,
        );
        res.expect("B20Factory::isB20");

        let (res, _) = direct_call(
            &mut provider,
            &mut evm,
            sender,
            PolicyRegistryStorage::ADDRESS,
            IPolicyRegistry::policyExistsCall { policyId: 1 }.abi_encode(),
            100_000,
        );
        res.expect("PolicyRegistry::policyExists");

        let recorded = observer.calls.lock().unwrap().clone();
        assert_eq!(recorded, ["factory", "policy"]);
    }

    #[test]
    fn activation_admin_address_controls_beryl_activation() {
        let admin = Address::repeat_byte(0xaa);
        let non_admin = Address::repeat_byte(0xbb);
        let feature = ActivationFeature::B20Asset.id();
        let mut provider = provider(BaseUpgrade::Beryl).with_activation_admin_address(Some(admin));
        let mut evm = evm();

        let (res, _) = direct_call(
            &mut provider,
            &mut evm,
            non_admin,
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::activateCall { feature }.abi_encode(),
            100_000,
        );
        assert!(matches!(res, Err(PrecompileError::Revert(_))), "non-admin must revert: {res:?}");

        let (res, spent) = direct_call(
            &mut provider,
            &mut evm,
            admin,
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::activateCall { feature }.abi_encode(),
            100_000,
        );
        res.expect("configured admin must activate");
        assert!(spent > 0);

        let (res, _) = direct_call(
            &mut provider,
            &mut evm,
            non_admin,
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::isActivatedCall { feature }.abi_encode(),
            100_000,
        );
        let out = res.expect("isActivated");
        assert!(IActivationRegistry::isActivatedCall::abi_decode_returns(out.bytes()).unwrap());
    }

    const IDENTITY_ADDR: Address = address!("0x0000000000000000000000000000000000000004");

    fn try_call(
        provider: &mut BaseEvm2Precompiles<BaseEvmTypes>,
        evm: &mut Evm<'_, BaseEvmTypes>,
        target: Address,
        input: Vec<u8>,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let message = Message::<BaseEvmTypes> {
            kind: MessageKind::Call,
            caller: Address::repeat_byte(0x11),
            destination: target,
            call_target: target,
            input: Bytes::from(input).into(),
            gas_limit: 100_000,
            ..Default::default()
        };
        let mut gas = GasTracker::new(message.gas_limit);
        provider.execute(evm, &message, &mut gas)
    }

    #[test]
    fn move_precompiles_is_atomic_and_handles_noops_and_duplicate_sources() {
        let mut provider = provider(BaseUpgrade::Cobalt);
        let mut evm = evm();
        let dest = Address::repeat_byte(0x42);
        let dest2 = Address::repeat_byte(0x43);

        // An invalid move later in the batch must leave earlier entries untouched.
        let err = provider.move_precompiles(&[
            (B20FactoryStorage::ADDRESS, dest),
            (dest, B20FactoryStorage::ADDRESS),
        ]);
        assert_eq!(err, Err(MovePrecompileError::NotAPrecompile(dest)));
        assert!(provider.contains(&B20FactoryStorage::ADDRESS));
        assert_eq!(
            provider.native(&B20FactoryStorage::ADDRESS),
            Some(BaseNativePrecompile::B20Factory)
        );
        assert!(!provider.contains(&dest));
        assert!(try_call(&mut provider, &mut evm, dest, Vec::new()).is_none());

        // Self-moves are no-ops even for non-precompiles.
        provider.move_precompiles(&[(dest, dest), (IDENTITY_ADDR, IDENTITY_ADDR)]).unwrap();
        assert!(provider.contains(&IDENTITY_ADDR));
        assert!(!provider.contains(&dest));

        // Duplicate sources in one batch only apply the first entry (matching evm2::PrecompileMap).
        provider.move_precompiles(&[(IDENTITY_ADDR, dest), (IDENTITY_ADDR, dest2)]).unwrap();
        assert!(!provider.contains(&IDENTITY_ADDR));
        assert!(provider.contains(&dest));
        assert!(!provider.contains(&dest2));
    }

    #[test]
    fn relocating_stock_and_fixed_native_precompiles_preserves_warm_addresses() {
        let mut provider = provider(BaseUpgrade::Cobalt);
        let mut evm = evm();
        let dest_stock = Address::repeat_byte(0x51);
        let dest_native = Address::repeat_byte(0x52);
        let dest_native_chained = Address::repeat_byte(0x53);

        provider
            .move_precompiles(&[
                (IDENTITY_ADDR, dest_stock),
                (B20FactoryStorage::ADDRESS, dest_native),
            ])
            .unwrap();

        assert!(!provider.contains(&IDENTITY_ADDR));
        assert!(!provider.contains(&B20FactoryStorage::ADDRESS));
        assert!(provider.contains(&dest_stock));
        assert!(provider.contains(&dest_native));
        assert_eq!(provider.native(&dest_stock), None);
        assert_eq!(provider.native(&dest_native), Some(BaseNativePrecompile::B20Factory));

        // `addresses` and `precompile_ids` reflect the relocated locations without duplicates.
        let addresses = provider.addresses();
        assert!(!addresses.contains(&IDENTITY_ADDR));
        assert!(!addresses.contains(&B20FactoryStorage::ADDRESS));
        assert_eq!(addresses.iter().filter(|a| **a == dest_stock).count(), 1);
        assert_eq!(addresses.iter().filter(|a| **a == dest_native).count(), 1);
        let ids = provider.precompile_ids();
        assert!(ids.contains(&(dest_stock, PrecompileId::Identity)));
        assert!(ids.contains(&(dest_native, PrecompileId::Custom(Cow::Borrowed(B20Factory::ID)))));

        // Vacated sources no longer execute; destinations dispatch to the moved precompiles.
        assert!(try_call(&mut provider, &mut evm, IDENTITY_ADDR, vec![1, 2, 3]).is_none());
        assert!(
            try_call(&mut provider, &mut evm, B20FactoryStorage::ADDRESS, Vec::new()).is_none()
        );
        let echo = try_call(&mut provider, &mut evm, dest_stock, vec![0xca, 0xfe])
            .expect("moved IDENTITY")
            .unwrap();
        assert_eq!(echo.bytes(), &[0xca, 0xfe]);
        let is_b20_call = IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode();
        let factory_out = try_call(&mut provider, &mut evm, dest_native, is_b20_call.clone())
            .expect("moved B20Factory")
            .unwrap();
        assert!(IB20Factory::isB20Call::abi_decode_returns(factory_out.bytes()).unwrap());

        // Chained relocation preserves dispatch to the underlying original precompile.
        provider.move_precompiles(&[(dest_native, dest_native_chained)]).unwrap();
        assert!(!provider.contains(&dest_native));
        assert!(provider.contains(&dest_native_chained));
        let chained_out = try_call(&mut provider, &mut evm, dest_native_chained, is_b20_call)
            .expect("chained B20Factory")
            .unwrap();
        assert!(IB20Factory::isB20Call::abi_decode_returns(chained_out.bytes()).unwrap());

        // Fork warmth invariant: warm_addresses still warms original fork addresses only.
        let mut warm = PrewarmSet::new();
        provider.warm_addresses(&mut warm);
        assert!(warm.is_warm(&IDENTITY_ADDR));
        assert!(warm.is_warm(&B20FactoryStorage::ADDRESS));
        assert!(!warm.is_warm(&dest_stock));
        assert!(!warm.is_warm(&dest_native));
        assert!(!warm.is_warm(&dest_native_chained));
    }

    #[test]
    fn swapping_and_overriding_stock_and_native_precompiles() {
        let mut provider = provider(BaseUpgrade::Cobalt);
        let mut evm = evm();
        let is_b20_call = IB20Factory::isB20Call { token: STABLECOIN_TOKEN }.abi_encode();

        // Atomic swap between a stock precompile and a fixed native precompile.
        provider
            .move_precompiles(&[
                (IDENTITY_ADDR, B20FactoryStorage::ADDRESS),
                (B20FactoryStorage::ADDRESS, IDENTITY_ADDR),
            ])
            .unwrap();

        assert_eq!(provider.native(&B20FactoryStorage::ADDRESS), None);
        assert_eq!(provider.native(&IDENTITY_ADDR), Some(BaseNativePrecompile::B20Factory));

        let ids = provider.precompile_ids();
        assert_eq!(
            ids.iter().filter(|(a, _)| *a == B20FactoryStorage::ADDRESS).collect::<Vec<_>>(),
            vec![&(B20FactoryStorage::ADDRESS, PrecompileId::Identity)]
        );
        assert_eq!(
            ids.iter().filter(|(a, _)| *a == IDENTITY_ADDR).collect::<Vec<_>>(),
            vec![&(IDENTITY_ADDR, PrecompileId::Custom(Cow::Borrowed(B20Factory::ID)))]
        );

        let echo = try_call(&mut provider, &mut evm, B20FactoryStorage::ADDRESS, vec![0xaa, 0xbb])
            .expect("swapped IDENTITY")
            .unwrap();
        assert_eq!(echo.bytes(), &[0xaa, 0xbb]);

        let factory_out = try_call(&mut provider, &mut evm, IDENTITY_ADDR, is_b20_call.clone())
            .expect("swapped B20Factory")
            .unwrap();
        assert!(IB20Factory::isB20Call::abi_decode_returns(factory_out.bytes()).unwrap());

        // Moving a fixed native onto an occupied stock address replaces the stock precompile.
        let mut override_provider = self::provider(BaseUpgrade::Cobalt);
        override_provider.move_precompiles(&[(B20FactoryStorage::ADDRESS, IDENTITY_ADDR)]).unwrap();
        assert!(!override_provider.contains(&B20FactoryStorage::ADDRESS));
        assert_eq!(
            override_provider.native(&IDENTITY_ADDR),
            Some(BaseNativePrecompile::B20Factory)
        );
        assert_eq!(
            override_provider.addresses().iter().filter(|a| **a == IDENTITY_ADDR).count(),
            1
        );
        let out = try_call(&mut override_provider, &mut evm, IDENTITY_ADDR, is_b20_call)
            .expect("native override on stock address")
            .unwrap();
        assert!(IB20Factory::isB20Call::abi_decode_returns(out.bytes()).unwrap());
    }

    #[test]
    fn relocating_dynamic_b20_tokens_preserves_original_storage_and_warmth() {
        let mut db = InMemoryDB::default();
        let stub =
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xfe])));
        db.insert_account_info(&STABLECOIN_TOKEN, stub.clone());
        db.insert_account_info(&ASSET_TOKEN, stub);
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            db,
            Precompiles::base(SpecId::OSAKA),
        );

        // Seed distinct total supplies at the two B-20 token addresses so dispatch proves which
        // token's storage is read.
        let mut journal = Evm2JournalStorageProvider::new(&mut evm, Address::ZERO);
        StorageCtx::enter(&mut journal, |ctx| {
            let mut stablecoin = B20StablecoinStorage::from_address(STABLECOIN_TOKEN, ctx);
            stablecoin.b20.total_supply.write(U256::from(42)).unwrap();
            let mut asset = B20AssetStorage::from_address(ASSET_TOKEN, ctx);
            asset.b20.total_supply.write(U256::from(99)).unwrap();
        });

        let mut provider = provider(BaseUpgrade::Cobalt);
        let dest = Address::repeat_byte(0x77);
        let total_supply_call = IB20::totalSupplyCall {}.abi_encode();

        // Relocate a dynamic B-20 stablecoin token to an arbitrary address.
        provider.move_precompiles(&[(STABLECOIN_TOKEN, dest)]).unwrap();
        assert!(!provider.contains(&STABLECOIN_TOKEN));
        assert!(provider.contains(&dest));
        assert_eq!(provider.native(&STABLECOIN_TOKEN), None);
        assert_eq!(
            provider.native(&dest),
            Some(BaseNativePrecompile::B20Token(B20Variant::Stablecoin))
        );
        assert!(!provider.addresses().contains(&STABLECOIN_TOKEN));
        assert!(provider.addresses().contains(&dest));
        assert!(
            provider.precompile_ids().contains(&(
                dest,
                PrecompileId::Custom(Cow::Borrowed(B20StablecoinPrecompile::ID)),
            ))
        );

        // Warmth invariant: neither the original dynamic token nor its destination is pre-warmed.
        let mut warm = PrewarmSet::new();
        provider.warm_addresses(&mut warm);
        assert!(!warm.is_warm(&STABLECOIN_TOKEN));
        assert!(!warm.is_warm(&dest));

        // Calling the vacated source returns None; calling dest reads STABLECOIN_TOKEN's storage.
        assert!(
            try_call(&mut provider, &mut evm, STABLECOIN_TOKEN, total_supply_call.clone())
                .is_none()
        );
        let out = try_call(&mut provider, &mut evm, dest, total_supply_call.clone())
            .expect("relocated stablecoin")
            .unwrap();
        assert_eq!(IB20::totalSupplyCall::abi_decode_returns(out.bytes()).unwrap(), U256::from(42));

        // Swap the relocated stablecoin (at `dest`) with `ASSET_TOKEN`.
        provider.move_precompiles(&[(dest, ASSET_TOKEN), (ASSET_TOKEN, dest)]).unwrap();
        let at_dest = try_call(&mut provider, &mut evm, dest, total_supply_call.clone())
            .expect("swapped asset at dest")
            .unwrap();
        assert_eq!(
            IB20::totalSupplyCall::abi_decode_returns(at_dest.bytes()).unwrap(),
            U256::from(99)
        );
        let at_asset = try_call(&mut provider, &mut evm, ASSET_TOKEN, total_supply_call.clone())
            .expect("swapped stablecoin at ASSET_TOKEN")
            .unwrap();
        assert_eq!(
            IB20::totalSupplyCall::abi_decode_returns(at_asset.bytes()).unwrap(),
            U256::from(42)
        );

        // Moving the stablecoin back to its original address restores unmoved dynamic behavior.
        provider.move_precompiles(&[(ASSET_TOKEN, STABLECOIN_TOKEN)]).unwrap();
        assert!(!provider.contains(&ASSET_TOKEN));
        assert!(provider.contains(&STABLECOIN_TOKEN));
        assert!(!provider.addresses().contains(&STABLECOIN_TOKEN));
        let restored = try_call(&mut provider, &mut evm, STABLECOIN_TOKEN, total_supply_call)
            .expect("restored stablecoin")
            .unwrap();
        assert_eq!(
            IB20::totalSupplyCall::abi_decode_returns(restored.bytes()).unwrap(),
            U256::from(42)
        );
    }

    fn abi_word(value: usize) -> [u8; 32] {
        U256::from(value).to_be_bytes()
    }

    fn abi_tail(bytes: &[u8]) -> Vec<u8> {
        let mut encoded = abi_word(bytes.len()).to_vec();
        encoded.extend_from_slice(bytes);
        encoded.resize(encoded.len().next_multiple_of(32), 0);
        encoded
    }

    fn aliased_calls(references: usize, call: &[u8]) -> Vec<u8> {
        let mut encoded = abi_word(references).to_vec();
        for _ in 0..references {
            encoded.extend_from_slice(&abi_word(references * 32));
        }
        encoded.extend(abi_tail(call));
        encoded
    }

    fn aliased_create_b20_calldata(
        salt: alloy_primitives::B256,
        references: usize,
        init_call: &[u8],
    ) -> Bytes {
        let params = abi_tail(
            &IB20Factory::B20AssetCreateParams {
                version: B20Variant::Asset.supported_version(),
                name: "Aliased Token".into(),
                symbol: "ALS".into(),
                initialAdmin: Address::repeat_byte(0xab),
                decimals: B20AssetStorage::MIN_DECIMALS,
            }
            .abi_encode(),
        );
        let head_len = 4 * 32;
        let mut calldata = IB20Factory::createB20Call::SELECTOR.to_vec();
        calldata.extend_from_slice(&abi_word(IB20Factory::B20Variant::ASSET as usize));
        calldata.extend_from_slice(salt.as_slice());
        calldata.extend_from_slice(&abi_word(head_len));
        calldata.extend_from_slice(&abi_word(head_len + params.len()));
        calldata.extend(params);
        calldata.extend(aliased_calls(references, init_call));
        calldata.into()
    }

    fn aliased_asset_params(string: &[u8]) -> Vec<u8> {
        let string_offset = abi_word(5 * 32);
        let mut params = abi_word(32).to_vec();
        params.extend_from_slice(&abi_word(usize::from(B20Variant::Asset.supported_version())));
        params.extend_from_slice(&string_offset);
        params.extend_from_slice(&string_offset);
        params.extend_from_slice(Address::repeat_byte(0xab).into_word().as_slice());
        params.extend_from_slice(&abi_word(usize::from(B20AssetStorage::MIN_DECIMALS)));
        params.extend(abi_tail(string));
        params
    }

    fn aliased_announce_calldata(references: usize, call: &[u8]) -> Bytes {
        let calls = aliased_calls(references, call);
        let id = abi_tail(b"aliased");
        let empty = abi_tail(b"");
        let head_len = 4 * 32;
        let mut calldata = crate::IB20Asset::announceCall::SELECTOR.to_vec();
        calldata.extend_from_slice(&abi_word(head_len));
        calldata.extend_from_slice(&abi_word(head_len + calls.len()));
        calldata.extend_from_slice(&abi_word(head_len + calls.len() + id.len()));
        calldata.extend_from_slice(&abi_word(head_len + calls.len() + id.len() + empty.len()));
        calldata.extend(calls);
        calldata.extend(id);
        calldata.extend_from_slice(&empty);
        calldata.extend_from_slice(&empty);
        calldata.into()
    }

    fn call_as(
        provider: &mut BaseEvm2Precompiles<BaseEvmTypes>,
        evm: &mut Evm<'static, BaseEvmTypes>,
        caller: Address,
        target: Address,
        input: Bytes,
        gas_limit: u64,
    ) -> Result<PrecompileOutput, PrecompileError> {
        let message = Message::<BaseEvmTypes> {
            kind: MessageKind::Call,
            caller,
            destination: target,
            call_target: target,
            input: input.into(),
            ..Default::default()
        };
        let mut gas = GasTracker::new(gas_limit);
        provider.execute(evm, &message, &mut gas).expect("installed precompile")
    }

    #[test]
    fn aliased_params_strings_are_charged_before_decoding_from_everest() {
        let admin = Address::repeat_byte(0x11);
        let string = vec![0xff; 2 * 1024 * 1024];
        let create: Bytes = IB20Factory::createB20Call {
            variant: IB20Factory::B20Variant::ASSET,
            salt: alloy_primitives::B256::repeat_byte(0x34),
            params: aliased_asset_params(&string).into(),
            initCalls: Vec::new(),
        }
        .abi_encode()
        .into();
        let calldata_gas = (create.len() as u64).div_ceil(32) * crate::CALLDATA_WORD_GAS;
        let string_gas = 2 * (string.len() as u64).div_ceil(32) * crate::CALLDATA_WORD_GAS;
        let gas_limit = 1_000_000;
        assert!(calldata_gas < gas_limit / 2);
        assert!(calldata_gas + string_gas > gas_limit);
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for (upgrade, expect_oog) in [(BaseUpgrade::Denim, false), (BaseUpgrade::Everest, true)] {
            let mut evm = evm();
            let mut provider = provider(upgrade).with_activation_admin_address(Some(admin));
            assert!(
                call_as(
                    &mut provider,
                    &mut evm,
                    admin,
                    ActivationRegistryStorage::ADDRESS,
                    activate.clone(),
                    gas_limit,
                )
                .is_ok(),
                "{upgrade:?}: activation must succeed",
            );
            let err = call_as(
                &mut provider,
                &mut evm,
                admin,
                B20FactoryStorage::ADDRESS,
                create.clone(),
                gas_limit,
            )
            .unwrap_err();
            assert_eq!(err.is_oog(), expect_oog, "{upgrade:?}: got {err:?}");
        }
    }

    #[test]
    fn create_b20_charges_full_batch_before_reverting_init_call() {
        let admin = Address::repeat_byte(0x11);
        let references = 256;
        let init_call = vec![0xff; 32 * 1024];
        let gas_limit = 1_000_000;
        assert!(init_call.len() as u64 / 32 * crate::CALLDATA_WORD_GAS < gas_limit);
        assert!(
            references as u64 * (init_call.len() as u64 / 32) * crate::CALLDATA_WORD_GAS
                > gas_limit
        );
        let create = aliased_create_b20_calldata(
            alloy_primitives::B256::repeat_byte(0x33),
            references,
            &init_call,
        );
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for (upgrade, expect_oog) in [(BaseUpgrade::Denim, false), (BaseUpgrade::Everest, true)] {
            let mut evm = evm();
            let mut provider = provider(upgrade).with_activation_admin_address(Some(admin));
            assert!(
                call_as(
                    &mut provider,
                    &mut evm,
                    admin,
                    ActivationRegistryStorage::ADDRESS,
                    activate.clone(),
                    gas_limit,
                )
                .is_ok()
            );
            let err = call_as(
                &mut provider,
                &mut evm,
                admin,
                B20FactoryStorage::ADDRESS,
                create.clone(),
                gas_limit,
            )
            .unwrap_err();
            assert_eq!(err.is_oog(), expect_oog, "{upgrade:?}: got {err:?}");
        }
    }

    #[test]
    fn announce_charges_full_batch_before_reverting_internal_call() {
        let admin = Address::repeat_byte(0x11);
        let salt = alloy_primitives::B256::repeat_byte(0x44);
        let (token, _) = B20Variant::Asset.compute_address(admin, salt);
        let references = 256;
        let internal_call = vec![0xff; 32 * 1024];
        let gas_limit = 1_000_000;
        assert!(internal_call.len() as u64 / 32 * crate::CALLDATA_WORD_GAS < gas_limit);
        assert!(
            references as u64 * (internal_call.len() as u64 / 32) * crate::CALLDATA_WORD_GAS
                > gas_limit
        );
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();
        let grant_operator: Bytes = IB20::grantRoleCall {
            role: alloy_primitives::keccak256("OPERATOR_ROLE"),
            account: admin,
        }
        .abi_encode()
        .into();
        let create: Bytes = IB20Factory::createB20Call {
            variant: IB20Factory::B20Variant::ASSET,
            salt,
            params: IB20Factory::B20AssetCreateParams {
                version: B20Variant::Asset.supported_version(),
                name: "Announced Token".into(),
                symbol: "ANN".into(),
                initialAdmin: admin,
                decimals: B20AssetStorage::MIN_DECIMALS,
            }
            .abi_encode()
            .into(),
            initCalls: vec![grant_operator],
        }
        .abi_encode()
        .into();
        let announce = aliased_announce_calldata(references, &internal_call);

        for (upgrade, expect_oog) in [(BaseUpgrade::Denim, false), (BaseUpgrade::Everest, true)] {
            let mut evm = evm();
            let mut provider = provider(upgrade).with_activation_admin_address(Some(admin));
            assert!(
                call_as(
                    &mut provider,
                    &mut evm,
                    admin,
                    ActivationRegistryStorage::ADDRESS,
                    activate.clone(),
                    gas_limit,
                )
                .is_ok()
            );
            assert!(
                call_as(
                    &mut provider,
                    &mut evm,
                    admin,
                    B20FactoryStorage::ADDRESS,
                    create.clone(),
                    gas_limit,
                )
                .is_ok()
            );
            let err = call_as(&mut provider, &mut evm, admin, token, announce.clone(), gas_limit)
                .unwrap_err();
            assert_eq!(err.is_oog(), expect_oog, "{upgrade:?}: got {err:?}");
        }
    }
}
