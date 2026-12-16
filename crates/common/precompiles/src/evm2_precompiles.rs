//! evm2 dispatch for Base native precompiles.

use alloc::{borrow::Cow, vec::Vec};

use alloy_primitives::Address;
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_precompile_storage::{
    Evm2PrecompileStorageProvider, Evm2TxOrigin, IntoEvm2PrecompileResult, StorageCtx,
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
    PolicyRegistryStorage, PrecompileCallObserver, TxContext, TxContextStorage,
    UpgradeGatedStorageFeatures,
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

    /// Returns the precompile identifier: the revm id for a fixed-address native precompile, and
    /// the unqualified variant name for a B-20 token (revm appends `@<token address>`).
    pub const fn id(self) -> &'static str {
        match self {
            Self::B20Factory => B20Factory::ID,
            Self::PolicyRegistry => PolicyRegistryPrecompile::ID,
            Self::ActivationRegistry => ActivationRegistry::ID,
            Self::TxContext => TxContext::ID,
            Self::NonceManager => NonceManager::ID,
            Self::B20Token(B20Variant::Stablecoin) => "B20StablecoinToken",
            Self::B20Token(B20Variant::Asset) => "B20AssetToken",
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
/// They cannot be relocated with [`PrecompileProvider::move_precompiles`]. A static precompile
/// moved onto a native address replaces the native one there, as in revm's `PrecompilesMap`.
#[derive(Debug, Clone)]
pub struct BaseEvm2Precompiles<T: EvmTypes, O = NoopPrecompileCallObserver> {
    inner: Precompiles<T>,
    upgrade: BaseUpgrade,
    activation_admin_address: Option<Address>,
    observer: O,
}

impl<T: EvmTypes> BaseEvm2Precompiles<T> {
    /// Serves Base native precompiles active at `upgrade` on top of the static set `inner`.
    pub const fn new(inner: Precompiles<T>, upgrade: BaseUpgrade) -> Self {
        Self {
            inner,
            upgrade,
            activation_admin_address: None,
            observer: NoopPrecompileCallObserver,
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

    /// Returns the native precompile served at `address`, if any.
    ///
    /// The static set takes precedence, so a static precompile moved onto a native address
    /// replaces it. The two sets are otherwise disjoint.
    pub fn native(&self, address: &Address) -> Option<BaseNativePrecompile> {
        if self.inner.as_map().contains(address) {
            return None;
        }
        self.native_outside_static(address)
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

    /// Fixed-address native precompiles not shadowed by a moved static precompile.
    fn fixed_natives(&self) -> impl Iterator<Item = (Address, BaseNativePrecompile)> + '_ {
        BaseNativePrecompile::fixed_at(self.upgrade)
            .filter(|(address, _)| !self.inner.as_map().contains(address))
    }
}

impl<T: EvmTypes, O: PrecompileCallObserver> BaseEvm2Precompiles<T, O> {
    fn run_native(
        &self,
        native: BaseNativePrecompile,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Result<PrecompileOutput, PrecompileError>
    where
        T::EvmExt: Evm2TxOrigin,
    {
        let upgrade = self.upgrade;
        let observer = self.observer.clone();
        let direct_call = message.is_direct_call();
        let calldata = if direct_call {
            message.input.as_owned().map_or_else(
                || Cow::Owned(evm.message_input(message).to_vec()),
                |bytes| Cow::Borrowed(bytes.as_ref()),
            )
        } else {
            // A delegated call is rejected before the calldata is read.
            Cow::Borrowed(&[][..])
        };
        let calldata = calldata.as_ref();
        StorageCtx::enter_direct_call(
            direct_call,
            || {
                Evm2PrecompileStorageProvider::new(
                    evm,
                    message,
                    Version::base(Self::NATIVE_GAS_SPEC).gas_params,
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
                    B20StablecoinPrecompile::run(
                        ctx,
                        calldata,
                        message.call_target,
                        upgrade,
                        observer,
                    )
                }
                BaseNativePrecompile::B20Token(B20Variant::Asset) => {
                    B20AssetPrecompile::run(ctx, calldata, message.call_target, upgrade, observer)
                }
            },
        )
        .into_evm2(gas)
    }
}

impl<T, O> PrecompileProvider<T> for BaseEvm2Precompiles<T, O>
where
    T: EvmTypes,
    T::EvmExt: Evm2TxOrigin,
    O: PrecompileCallObserver,
{
    fn addresses(&self) -> Vec<Address> {
        let mut addresses = self.inner.addresses();
        addresses.extend(self.fixed_natives().map(|(address, _)| address));
        addresses
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
        for (address, _) in BaseNativePrecompile::fixed_at(self.upgrade) {
            warm.warm(&address);
        }
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        let mut ids = self.inner.precompile_ids();
        ids.extend(
            self.fixed_natives().map(|(address, native)| {
                (address, PrecompileId::Custom(Cow::Borrowed(native.id())))
            }),
        );
        ids
    }

    fn contains(&self, address: &Address) -> bool {
        self.inner.as_map().contains(address) || self.native_outside_static(address).is_some()
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        match self.native(&message.call_target) {
            Some(native) => Some(self.run_native(native, evm, message, gas)),
            None => self.inner.execute(evm, message, gas),
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "revm")]
    use std::collections::BTreeSet;

    #[cfg(feature = "revm")]
    use alloy_evm::precompiles::Precompile as _;
    use alloy_primitives::{Bytes, address};
    use alloy_sol_types::SolError;
    use base_precompile_storage::DelegateCallNotAllowed;
    use evm2::{
        BaseEvmConfigSelector, Evm, EvmTypesHost, Precompiles, SpecId, env::BlockEnv,
        evm::InMemoryDB, interpreter::MessageKind, registry::TxRegistry,
    };

    use super::*;
    use crate::B20Variant;
    #[cfg(feature = "revm")]
    use crate::BasePrecompiles;

    /// Minimal EVM types whose extension reports a transaction origin, as native precompiles need.
    #[derive(Debug)]
    struct TestTypes;

    #[derive(Debug, Default)]
    struct TestExt;

    impl Evm2TxOrigin for TestExt {
        fn tx_origin(&self) -> Address {
            Address::ZERO
        }
    }

    impl EvmTypesHost for TestTypes {
        type ConfigSelector = BaseEvmConfigSelector;
        type SpecId = SpecId;
        type Tx = ();
        type EvmExt = TestExt;
        type MessageExt = ();
        type MessageResultExt = ();
        type TxEnvExt = ();
        type TxResultExt = ();
        type BlockEnvExt = ();
        type Host<'a> = Evm<'a, Self>;
    }

    /// A B-20 stablecoin token address (prefix `0xb2`, discriminant at byte 10).
    const STABLECOIN_TOKEN: Address = address!("0xb200000000000000000001aaaaaaaaaaaaaaaaaa");

    fn evm() -> Evm<'static, TestTypes> {
        Evm::<TestTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<TestTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            Precompiles::base(SpecId::OSAKA),
        )
    }

    fn provider(upgrade: BaseUpgrade) -> BaseEvm2Precompiles<TestTypes> {
        BaseEvm2Precompiles::new(Precompiles::base(SpecId::OSAKA), upgrade)
    }

    /// Addresses and ids of native precompiles, without the shared static set.
    #[cfg(feature = "revm")]
    type NativeIds = BTreeSet<(Address, String)>;

    /// The native precompiles each engine (evm2, revm) installs at `upgrade`.
    #[cfg(feature = "revm")]
    fn native_ids(upgrade: BaseUpgrade) -> (NativeIds, NativeIds) {
        let statics: BTreeSet<_> =
            Precompiles::<TestTypes>::base(SpecId::OSAKA).addresses().into_iter().collect();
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
        let message = Message::<TestTypes> {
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
            let message = Message::<TestTypes> {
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
}
