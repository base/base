//! evm2 dispatch for Base native precompiles.

use alloc::{borrow::Cow, vec::Vec};

use alloy_primitives::Address;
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
    ) -> Result<PrecompileOutput, PrecompileError> {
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
    use std::sync::{Arc, Mutex};

    #[cfg(feature = "revm")]
    use alloy_evm::precompiles::Precompile as _;
    use alloy_primitives::{Bytes, U256, address};
    use alloy_sol_types::{SolCall, SolError};
    use base_precompile_storage::DelegateCallNotAllowed;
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
        ActivationFeature, B20Variant, IActivationRegistry, IB20, IB20Factory, INonceManager,
        IPolicyRegistry, ITransactionContext, PrecompileCallMetric, PrecompileCallOutcome,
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
}
