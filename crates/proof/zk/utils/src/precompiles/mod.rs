//! [`PrecompileProvider`] for FPVM-accelerated rollup precompiles.

use alloc::string::String;

use alloy_evm::precompiles::PrecompilesMap;
#[cfg(target_os = "zkvm")]
use alloy_evm::precompiles::{DynPrecompile, Precompile};
use alloy_primitives::Address;
use base_common_evm::{BasePrecompiles, BaseSpecId};
use base_common_precompiles::PrecompileCallObserver;
#[cfg(any(test, target_os = "zkvm"))]
use revm::precompile::PrecompileId;
use revm::{
    context::{Cfg, ContextTr},
    handler::PrecompileProvider,
    interpreter::{CallInputs, InterpreterResult},
};

mod custom;
pub use custom::CustomCrypto;

mod factory;
pub use factory::ZkvmBaseEvmFactory;

/// Names emitted with a `precompile-` prefix in `zkVM` `cycle-tracker-report` events.
pub mod cycle_tracker {
    /// Individual tracker names without the `precompile-` prefix.
    pub mod names {
        /// BN254 addition.
        pub const BN_ADD: &str = "bn-add";
        /// BN254 scalar multiplication.
        pub const BN_MUL: &str = "bn-mul";
        /// BN254 pairing check.
        pub const BN_PAIR: &str = "bn-pair";
        /// ECDSA recovery.
        pub const EC_RECOVER: &str = "ec-recover";
        /// P-256 signature verification.
        pub const P256_VERIFY: &str = "p256-verify";
        /// KZG point evaluation.
        pub const KZG_EVAL: &str = "kzg-eval";
    }
}

/// Get the cycle tracker name for a precompile by its ID.
/// Returns None if the precompile is not accelerated/tracked.
#[cfg(any(test, target_os = "zkvm"))]
#[inline]
const fn get_precompile_tracker_name(id: &PrecompileId) -> Option<&'static str> {
    match id {
        PrecompileId::Bn254Add => Some(cycle_tracker::names::BN_ADD),
        PrecompileId::Bn254Mul => Some(cycle_tracker::names::BN_MUL),
        PrecompileId::Bn254Pairing => Some(cycle_tracker::names::BN_PAIR),
        PrecompileId::EcRec => Some(cycle_tracker::names::EC_RECOVER),
        PrecompileId::P256Verify => Some(cycle_tracker::names::P256_VERIFY),
        PrecompileId::KzgPointEvaluation => Some(cycle_tracker::names::KZG_EVAL),
        _ => None,
    }
}

/// SP1 cycle-tracker observer for Base-native precompile operations.
#[derive(Debug, Default, Clone, Copy)]
pub struct Sp1CycleObserver;

impl PrecompileCallObserver for Sp1CycleObserver {
    const RECORDS_CALLS: bool = false;

    fn start(&self, label: &'static str) {
        let _ = label;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-start: {label}");
    }

    fn end(&self, label: &'static str) {
        let _ = label;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-end: {label}");
    }
}

/// The ZKVM-cycle-tracking precompiles.
#[derive(Debug)]
pub struct BaseZkvmPrecompiles {
    /// The installed Base precompile map, with ZKVM-specific wrappers layered on top.
    inner: PrecompilesMap,
    /// The [`BaseSpecId`] of the precompiles.
    spec: BaseSpecId,
    /// Activation registry admin address.
    activation_admin_address: Option<Address>,
}

impl BaseZkvmPrecompiles {
    /// Create a new precompile provider with the given [`BaseSpecId`].
    #[inline]
    pub fn new_with_spec(spec: BaseSpecId) -> Self {
        Self::new_with_spec_and_activation_admin_address(spec, None)
    }

    /// Create a new precompile provider with the given [`BaseSpecId`] and activation admin.
    #[inline]
    pub fn new_with_spec_and_activation_admin_address(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
    ) -> Self {
        let inner = Self::installed_precompiles(spec, activation_admin_address);

        Self { inner, spec, activation_admin_address }
    }

    /// Rebuilds this provider with `activation_admin_address`.
    #[inline]
    pub fn with_activation_admin_address(self, activation_admin_address: Option<Address>) -> Self {
        Self::new_with_spec_and_activation_admin_address(self.spec, activation_admin_address)
    }

    fn installed_precompiles(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
    ) -> PrecompilesMap {
        let mut precompiles = BasePrecompiles::new_with_spec(spec)
            .with_activation_admin_address(activation_admin_address)
            .install_with_observer(Sp1CycleObserver);
        Self::install_cycle_trackers(&mut precompiles);
        precompiles
    }

    #[cfg(target_os = "zkvm")]
    fn install_cycle_trackers(precompiles: &mut PrecompilesMap) {
        precompiles.map_cacheable_precompiles(|_, precompile| {
            let id = precompile.precompile_id().clone();
            if let Some(tracker_name) = get_precompile_tracker_name(&id) {
                DynPrecompile::new(id, move |input| {
                    println!("cycle-tracker-report-start: precompile-{}", tracker_name);
                    let result = precompile.call(input);
                    println!("cycle-tracker-report-end: precompile-{}", tracker_name);
                    result
                })
            } else {
                precompile
            }
        });
    }

    #[cfg(not(target_os = "zkvm"))]
    const fn install_cycle_trackers(_precompiles: &mut PrecompilesMap) {}
}

impl<CTX> PrecompileProvider<CTX> for BaseZkvmPrecompiles
where
    CTX: ContextTr<Cfg: Cfg<Spec = BaseSpecId>>,
    PrecompilesMap: PrecompileProvider<CTX, Output = InterpreterResult>,
{
    type Output = InterpreterResult;

    #[inline]
    fn set_spec(&mut self, spec: <CTX::Cfg as Cfg>::Spec) -> bool {
        if spec == self.spec {
            return false;
        }
        *self =
            Self::new_with_spec_and_activation_admin_address(spec, self.activation_admin_address);
        true
    }

    #[inline]
    fn run(
        &mut self,
        context: &mut CTX,
        inputs: &CallInputs,
    ) -> Result<Option<Self::Output>, String> {
        <PrecompilesMap as PrecompileProvider<CTX>>::run(&mut self.inner, context, inputs)
    }

    #[inline]
    fn warm_addresses(&self) -> &revm::primitives::AddressSet {
        <PrecompilesMap as PrecompileProvider<CTX>>::warm_addresses(&self.inner)
    }

    #[inline]
    fn contains(&self, address: &Address) -> bool {
        self.inner.get(address).is_some()
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use alloy_evm::{EvmEnv, EvmFactory, precompiles::PrecompilesMap};
    use alloy_primitives::{B256, Bytes, U256, keccak256};
    use alloy_sol_types::{SolCall, SolValue};
    use base_common_evm::{BaseContext, BaseEvmFactory, BaseUpgrade, DefaultBase as _};
    use base_common_precompiles::{
        ActivationFeature, ActivationRegistryStorage, B20AssetStorage, B20FactoryStorage,
        B20Variant, CALLDATA_WORD_GAS, IActivationRegistry, IB20, IB20Asset, IB20Factory,
        INonceManager, IPolicyRegistry, ITransactionContext, NonceManagerStorage,
        PRECOMPILE_CALL_BASE_GAS, PolicyRegistryStorage, TxContextStorage,
    };
    use revm::{
        Context,
        context::CfgEnv,
        context_interface::cfg::GasParams,
        database::{EmptyDB, InMemoryDB},
        handler::{EvmTr, PrecompileProvider},
        interpreter::{CallInput, CallScheme, CallValue, InstructionResult},
        state::{AccountInfo, Bytecode},
    };
    use revm_precompile::secp256r1;

    use super::*;

    type TestContext = BaseContext<EmptyDB>;

    /// Creates a [`CallInputs`] with `bytecode_address` set to the given address
    /// and `target_address` set to zero, simulating a DELEGATECALL scenario.
    fn create_call_inputs(address: Address, input: Bytes, gas_limit: u64) -> CallInputs {
        CallInputs {
            input: CallInput::Bytes(input),
            gas_limit,
            bytecode_address: address,
            target_address: Address::ZERO, // Simulates DELEGATECALL context
            caller: Address::ZERO,
            value: CallValue::Transfer(U256::ZERO),
            scheme: CallScheme::Call,
            is_static: false,
            return_memory_offset: 0..0,
            known_bytecode: Default::default(),
            reservoir: 0,
            charged_new_account_state_gas: false,
        }
    }

    fn create_test_context() -> TestContext {
        Context::base().with_db(EmptyDB::new())
    }

    // ===== Precompile Provider Functional Tests =====

    /// Test that precompiles are looked up by `bytecode_address`, not `target_address`.
    /// This is critical for DELEGATECALL scenarios where these addresses differ.
    #[test]
    fn test_precompile_lookup_uses_bytecode_address() {
        let mut ctx = create_test_context();
        let mut precompiles =
            BaseZkvmPrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Bedrock));

        // SHA256 precompile at address 0x02
        let sha256_addr = revm::precompile::u64_to_address(2);

        // Create inputs where bytecode_address != target_address (DELEGATECALL scenario)
        let call_inputs = create_call_inputs(sha256_addr, Bytes::from_static(b"test"), u64::MAX);

        // Verify target_address is different from bytecode_address
        assert_ne!(call_inputs.bytecode_address, call_inputs.target_address);

        // Should find the precompile via bytecode_address
        let result = precompiles.run(&mut ctx, &call_inputs).unwrap();
        assert!(result.is_some(), "Precompile should be found via bytecode_address");

        let interpreter_result = result.unwrap();
        assert_eq!(interpreter_result.result, InstructionResult::Return);
        assert!(!interpreter_result.output.is_empty());
    }

    /// Test that a non-existent precompile returns None.
    #[test]
    fn test_run_nonexistent_precompile() {
        let mut ctx = create_test_context();
        let mut precompiles =
            BaseZkvmPrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Bedrock));

        let fake_addr = Address::from_slice(&[0xFFu8; 20]);
        let call_inputs = create_call_inputs(fake_addr, Bytes::new(), u64::MAX);

        let result = precompiles.run(&mut ctx, &call_inputs).unwrap();
        assert!(result.is_none());
    }

    /// Test out-of-gas handling for precompiles.
    #[test]
    fn test_run_out_of_gas() {
        let mut ctx = create_test_context();
        let mut precompiles =
            BaseZkvmPrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Bedrock));

        let sha256_addr = revm::precompile::u64_to_address(2);
        let call_inputs = create_call_inputs(sha256_addr, Bytes::from_static(b"test"), 0);

        let result = precompiles.run(&mut ctx, &call_inputs).unwrap();
        assert!(result.is_some());

        let interpreter_result = result.unwrap();
        assert_eq!(interpreter_result.result, InstructionResult::PrecompileOOG);
    }

    /// Test `SharedBuffer` input handling.
    #[test]
    fn test_run_with_shared_buffer_empty() {
        let mut ctx = create_test_context();
        let mut precompiles =
            BaseZkvmPrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Bedrock));

        let sha256_addr = revm::precompile::u64_to_address(2);
        let call_inputs = CallInputs {
            input: CallInput::SharedBuffer(0..0),
            gas_limit: u64::MAX,
            bytecode_address: sha256_addr,
            target_address: Address::ZERO,
            caller: Address::ZERO,
            value: CallValue::Transfer(U256::ZERO),
            scheme: CallScheme::Call,
            is_static: false,
            return_memory_offset: 0..0,
            known_bytecode: Default::default(),
            reservoir: 0,
            charged_new_account_state_gas: false,
        };

        let result = precompiles.run(&mut ctx, &call_inputs).unwrap();
        assert!(result.is_some());
    }

    // ===== Cycle Tracker Name Tests =====

    #[test]
    fn test_precompile_tracker_name_bn_add() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Add),
            Some(cycle_tracker::names::BN_ADD)
        );
    }

    #[test]
    fn test_precompile_tracker_name_bn_mul() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Mul),
            Some(cycle_tracker::names::BN_MUL)
        );
    }

    #[test]
    fn test_precompile_tracker_name_bn_pair() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Pairing),
            Some(cycle_tracker::names::BN_PAIR)
        );
    }

    #[test]
    fn test_precompile_tracker_name_ecrecover() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::EcRec),
            Some(cycle_tracker::names::EC_RECOVER)
        );
    }

    #[test]
    fn test_precompile_tracker_name_p256verify() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::P256Verify),
            Some(cycle_tracker::names::P256_VERIFY)
        );
    }

    #[test]
    fn test_precompile_tracker_name_kzg_eval() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::KzgPointEvaluation),
            Some(cycle_tracker::names::KZG_EVAL)
        );
    }

    #[test]
    fn test_unknown_precompile_returns_none() {
        // SHA256 is a precompile but not accelerated/tracked
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Sha256), None);
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Identity), None);
    }

    // ===== Consistency Tests =====

    #[test]
    fn test_zkvm_precompiles_match_base_evm_precompiles() {
        for spec in BaseUpgrade::VARIANTS.iter().copied().map(BaseSpecId::new) {
            let base_precompiles = BasePrecompiles::new_with_spec(spec).install();
            let zkvm_precompiles = BaseZkvmPrecompiles::new_with_spec(spec);

            let base_addresses: Vec<_> =
                <PrecompilesMap as PrecompileProvider<TestContext>>::warm_addresses(
                    &base_precompiles,
                )
                .iter()
                .copied()
                .collect();
            let zkvm_addresses: Vec<_> =
                <BaseZkvmPrecompiles as PrecompileProvider<TestContext>>::warm_addresses(
                    &zkvm_precompiles,
                )
                .iter()
                .copied()
                .collect();

            assert_eq!(
                zkvm_addresses.len(),
                base_addresses.len(),
                "ZKVM and Base EVM precompile counts must match for {spec:?}",
            );

            for address in &base_addresses {
                assert!(
                    <BaseZkvmPrecompiles as PrecompileProvider<TestContext>>::contains(
                        &zkvm_precompiles,
                        address,
                    ),
                    "ZKVM precompiles missing Base EVM precompile {address:?} for {spec:?}",
                );
            }

            for address in &zkvm_addresses {
                assert!(
                    <PrecompilesMap as PrecompileProvider<TestContext>>::contains(
                        &base_precompiles,
                        address,
                    ),
                    "ZKVM precompiles contain non-Base EVM precompile {address:?} for {spec:?}",
                );
            }
        }
    }

    #[test]
    fn test_zkvm_precompiles_match_beryl_dynamic_installation() {
        let (token_address, _) =
            B20Variant::Asset.compute_address(Address::repeat_byte(0x11), B256::repeat_byte(0x22));

        let installed_addresses = [
            B20FactoryStorage::ADDRESS,
            PolicyRegistryStorage::ADDRESS,
            ActivationRegistryStorage::ADDRESS,
            token_address,
        ];

        for (upgrade, expected) in [
            (BaseUpgrade::Azul, false),
            (BaseUpgrade::Beryl, true),
            (BaseUpgrade::Cobalt, true),
            (BaseUpgrade::Denim, true),
            (BaseUpgrade::Everest, true),
            (BaseUpgrade::Zenith, true),
        ] {
            let spec = BaseSpecId::new(upgrade);
            let base_precompiles = BasePrecompiles::new_with_spec(spec).install();
            let zkvm_precompiles = BaseZkvmPrecompiles::new_with_spec(spec);

            for address in installed_addresses {
                assert_eq!(
                    base_precompiles.get(&address).is_some(),
                    expected,
                    "Base EVM install state changed for {address:?} at {upgrade:?}",
                );
                assert_eq!(
                    <BaseZkvmPrecompiles as PrecompileProvider<TestContext>>::contains(
                        &zkvm_precompiles,
                        &address,
                    ),
                    expected,
                    "ZKVM install state diverged for {address:?} at {upgrade:?}",
                );
            }
        }
    }

    #[test]
    fn native_calls_match_on_execution_and_proof_factories_across_everest() {
        let admin = Address::repeat_byte(0x11);
        let salt = B256::repeat_byte(0x22);
        let (asset, _) = B20Variant::Asset.compute_address(admin, salt);
        let (stablecoin, _) = B20Variant::Stablecoin.compute_address(admin, salt);
        let mut db = InMemoryDB::default();
        for token in [asset, stablecoin] {
            db.insert_account_info(
                token,
                AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xef]))),
            );
        }
        let feature = ActivationFeature::B20Asset.id();
        let nonce =
            |key| INonceManager::getNonceCall { account: admin, nonceKey: key }.abi_encode();
        let calls = [
            (asset, IB20::totalSupplyCall {}.abi_encode(), InstructionResult::Return),
            (stablecoin, IB20::totalSupplyCall {}.abi_encode(), InstructionResult::Return),
            (
                B20FactoryStorage::ADDRESS,
                IB20Factory::isB20InitializedCall { token: asset }.abi_encode(),
                InstructionResult::Return,
            ),
            (
                PolicyRegistryStorage::ADDRESS,
                IPolicyRegistry::policyExistsCall { policyId: 8 }.abi_encode(),
                InstructionResult::Return,
            ),
            (
                TxContextStorage::ADDRESS,
                ITransactionContext::getTransactionSenderCall {}.abi_encode(),
                InstructionResult::Return,
            ),
            (NonceManagerStorage::ADDRESS, nonce(U256::ONE), InstructionResult::Return),
            (NonceManagerStorage::ADDRESS, nonce(U256::ZERO), InstructionResult::Revert),
            (
                ActivationRegistryStorage::ADDRESS,
                IActivationRegistry::activateCall { feature }.abi_encode(),
                InstructionResult::Return,
            ),
        ];
        for upgrade in [BaseUpgrade::Denim, BaseUpgrade::Everest] {
            let env =
                EvmEnv::new(CfgEnv::new_with_spec(BaseSpecId::new(upgrade)), Default::default());
            let mut execution =
                BaseEvmFactory::new(Some(admin)).create_evm(db.clone(), env.clone());
            let mut proof = ZkvmBaseEvmFactory::new_with_activation_admin_address(Some(admin))
                .create_evm(db.clone(), env);
            let (execution_ctx, _, execution_map, _) = execution.all_mut();
            let (proof_ctx, _, proof_map, _) = proof.all_mut();
            if upgrade == BaseUpgrade::Everest {
                // One affordable warm read, on a token absent from both fixture databases.
                let (unloaded, _) = B20Variant::Asset.compute_address(admin, B256::ZERO);
                let data = IB20Factory::isB20InitializedCall { token: unloaded }.abi_encode();
                let gas = PRECOMPILE_CALL_BASE_GAS
                    + CALLDATA_WORD_GAS * (data.len() as u64).div_ceil(32)
                    + GasParams::default().warm_storage_read_cost();
                let mut call = create_call_inputs(B20FactoryStorage::ADDRESS, data.into(), gas);
                call.target_address = B20FactoryStorage::ADDRESS;
                let execution_result = execution_map.run(execution_ctx, &call).unwrap().unwrap();
                let proof_result = proof_map.run(proof_ctx, &call).unwrap().unwrap();
                assert_eq!(execution_result.result, InstructionResult::PrecompileOOG);
                assert_eq!(execution_result, proof_result);
                assert!(
                    !execution_ctx.journaled_state.database.cache.accounts.contains_key(&unloaded)
                );
                assert!(!proof_ctx.journaled_state.database.cache.accounts.contains_key(&unloaded));
            }
            for (address, data, expected) in &calls {
                let mut call =
                    create_call_inputs(*address, Bytes::copy_from_slice(data), 1_000_000);
                call.target_address = *address;
                call.caller = admin;
                let result = execution_map
                    .run(execution_ctx, &call)
                    .unwrap()
                    .expect("installed execution precompile");
                let proof_result =
                    proof_map.run(proof_ctx, &call).unwrap().expect("installed proof precompile");
                assert_eq!(result.result, *expected, "{address} at {upgrade:?}");
                assert_eq!(
                    result, proof_result,
                    "status, output or gas at {address} on {upgrade:?}"
                );
                assert_eq!(execution_ctx.journaled_state.state, proof_ctx.journaled_state.state);
                assert_eq!(execution_ctx.journaled_state.logs, proof_ctx.journaled_state.logs);
            }
            assert!(!execution_ctx.journaled_state.logs.is_empty(), "activation must emit a log");
        }
    }

    /// A 32-byte big-endian ABI word.
    fn abi_word(value: usize) -> [u8; 32] {
        U256::from(value).to_be_bytes()
    }

    /// The ABI tail of a `bytes` or `string` value: its length, then its bytes padded to a word.
    fn abi_tail(bytes: &[u8]) -> Vec<u8> {
        let mut encoded = abi_word(bytes.len()).to_vec();
        encoded.extend_from_slice(bytes);
        encoded.resize(encoded.len().next_multiple_of(32), 0);
        encoded
    }

    /// The ABI tail of a `bytes[]` whose `references` offsets all point at one copy of `call`.
    fn aliased_calls(references: usize, call: &[u8]) -> Vec<u8> {
        let mut encoded = abi_word(references).to_vec();
        for _ in 0..references {
            // Offsets count from the first offset word, so the shared call follows all of them.
            encoded.extend_from_slice(&abi_word(references * 32));
        }
        encoded.extend(abi_tail(call));
        encoded
    }

    /// Encodes an asset `createB20` whose `references` init calls all point at one `init_call`.
    fn aliased_create_b20_calldata(salt: B256, references: usize, init_call: &[u8]) -> Bytes {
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
        // Head: variant, salt, then the offsets of `params` and `initCalls`.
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

    /// Encodes asset `createB20` `params` whose `name` and `symbol` both point at one `string`.
    fn aliased_asset_params(string: &[u8]) -> Vec<u8> {
        // Both string offsets point past the five head words, at the one shared tail.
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

    /// Encodes an `announce` whose `references` internal calls all point at one `call`.
    fn aliased_announce_calldata(references: usize, call: &[u8]) -> Bytes {
        let calls = aliased_calls(references, call);
        let id = abi_tail(b"aliased");
        let empty = abi_tail(b"");
        // Head: the offsets of `internalCalls`, `id`, `description` and `uri`.
        let head_len = 4 * 32;
        let mut calldata = IB20Asset::announceCall::SELECTOR.to_vec();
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

    /// Runs `calls` in order as `caller`, the activation admin, on fresh execution and proof EVMs
    /// at `upgrade`. Asserts each call's status, and that both precompile sets agree on every
    /// result, the journaled state and the logs.
    fn assert_calls_on_both_factories(
        upgrade: BaseUpgrade,
        caller: Address,
        gas_limit: u64,
        calls: &[(Address, Bytes, InstructionResult)],
    ) {
        let env = EvmEnv::new(CfgEnv::new_with_spec(BaseSpecId::new(upgrade)), Default::default());
        let mut execution =
            BaseEvmFactory::new(Some(caller)).create_evm(InMemoryDB::default(), env.clone());
        let mut proof = ZkvmBaseEvmFactory::new_with_activation_admin_address(Some(caller))
            .create_evm(InMemoryDB::default(), env);
        let (execution_ctx, _, execution_map, _) = execution.all_mut();
        let (proof_ctx, _, proof_map, _) = proof.all_mut();
        for (address, data, expected) in calls {
            let mut call = create_call_inputs(*address, data.clone(), gas_limit);
            call.target_address = *address;
            call.caller = caller;
            let result = execution_map
                .run(execution_ctx, &call)
                .unwrap()
                .expect("installed execution precompile");
            let proof_result =
                proof_map.run(proof_ctx, &call).unwrap().expect("installed proof precompile");
            assert_eq!(result.result, *expected, "{address} at {upgrade:?}");
            assert_eq!(result, proof_result, "status, output or gas at {address} on {upgrade:?}");
            assert_eq!(execution_ctx.journaled_state.state, proof_ctx.journaled_state.state);
            assert_eq!(execution_ctx.journaled_state.logs, proof_ctx.journaled_state.logs);
        }
    }

    /// An aliased `createB20` costs little calldata but routes every reference. From Everest the
    /// routed bytes are charged up front, so the same call that fits its gas limit at Denim runs
    /// out of gas, identically on the execution and proof precompile sets.
    #[test]
    fn aliased_create_b20_runs_out_of_gas_from_everest_on_both_factories() {
        let admin = Address::repeat_byte(0x11);
        let references = 256;
        let init_call = IB20Asset::extraMetadataCall { key: "k".repeat(32 * 1024) }.abi_encode();
        let routed_calldata_gas =
            references as u64 * (init_call.len() as u64).div_ceil(32) * CALLDATA_WORD_GAS;
        let gas_limit = 1_000_000;
        assert!(routed_calldata_gas > gas_limit, "the routed bytes must not fit the gas limit");
        let create = aliased_create_b20_calldata(B256::repeat_byte(0x33), references, &init_call);
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for (upgrade, expected) in [
            (BaseUpgrade::Denim, InstructionResult::Return),
            (BaseUpgrade::Everest, InstructionResult::PrecompileOOG),
        ] {
            assert_calls_on_both_factories(
                upgrade,
                admin,
                gas_limit,
                &[
                    (
                        ActivationRegistryStorage::ADDRESS,
                        activate.clone(),
                        InstructionResult::Return,
                    ),
                    (B20FactoryStorage::ADDRESS, create.clone(), expected),
                ],
            );
        }
    }

    /// An asset `createB20` whose `name` and `symbol` alias one string that is not UTF-8. At Denim
    /// the factory decodes `params` and reverts on the invalid string. From Everest each string is
    /// charged before that decode, so the same call runs out of gas first, identically on the
    /// execution and proof precompile sets.
    #[test]
    fn aliased_params_strings_are_charged_before_decoding_from_everest_on_both_factories() {
        let admin = Address::repeat_byte(0x11);
        let string = alloc::vec![0xff; 2 * 1024 * 1024];
        let create: Bytes = IB20Factory::createB20Call {
            variant: IB20Factory::B20Variant::ASSET,
            salt: B256::repeat_byte(0x34),
            params: aliased_asset_params(&string).into(),
            initCalls: Vec::new(),
        }
        .abi_encode()
        .into();
        let calldata_gas = (create.len() as u64).div_ceil(32) * CALLDATA_WORD_GAS;
        let string_gas = 2 * (string.len() as u64).div_ceil(32) * CALLDATA_WORD_GAS;
        let gas_limit = 1_000_000;
        assert!(calldata_gas < gas_limit / 2, "the call must leave Denim room to reach the decode");
        assert!(
            calldata_gas + string_gas > gas_limit,
            "the string charge must not fit the gas limit"
        );
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for (upgrade, expected) in [
            (BaseUpgrade::Denim, InstructionResult::Revert),
            (BaseUpgrade::Everest, InstructionResult::PrecompileOOG),
        ] {
            assert_calls_on_both_factories(
                upgrade,
                admin,
                gas_limit,
                &[
                    (
                        ActivationRegistryStorage::ADDRESS,
                        activate.clone(),
                        InstructionResult::Return,
                    ),
                    (B20FactoryStorage::ADDRESS, create.clone(), expected),
                ],
            );
        }
    }

    /// An `announce` whose entries alias one long `isAnnouncementIdUsed(string)` call decodes that
    /// string once per entry. From Everest each entry pays for its bytes, so the call that fits
    /// its gas limit at Denim runs out of gas, identically on the execution and proof precompile
    /// sets.
    #[test]
    fn aliased_announce_runs_out_of_gas_from_everest_on_both_factories() {
        let admin = Address::repeat_byte(0x11);
        let salt = B256::repeat_byte(0x44);
        let (token, _) = B20Variant::Asset.compute_address(admin, salt);
        let references = 256;
        let lookup = IB20Asset::isAnnouncementIdUsedCall { id: "k".repeat(32 * 1024) }.abi_encode();
        let routed_calldata_gas =
            references as u64 * (lookup.len() as u64).div_ceil(32) * CALLDATA_WORD_GAS;
        let gas_limit = 1_000_000;
        assert!(routed_calldata_gas > gas_limit, "the routed bytes must not fit the gas limit");
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();
        // `announce` needs the operator role, granted here to the creator as an init call.
        let grant_operator: Bytes =
            IB20::grantRoleCall { role: keccak256("OPERATOR_ROLE"), account: admin }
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
            initCalls: Vec::from([grant_operator]),
        }
        .abi_encode()
        .into();
        let announce = aliased_announce_calldata(references, &lookup);

        for (upgrade, expected) in [
            (BaseUpgrade::Denim, InstructionResult::Return),
            (BaseUpgrade::Everest, InstructionResult::PrecompileOOG),
        ] {
            assert_calls_on_both_factories(
                upgrade,
                admin,
                gas_limit,
                &[
                    (
                        ActivationRegistryStorage::ADDRESS,
                        activate.clone(),
                        InstructionResult::Return,
                    ),
                    (B20FactoryStorage::ADDRESS, create.clone(), InstructionResult::Return),
                    (token, announce.clone(), expected),
                ],
            );
        }
    }

    /// A reverting first init call must not run before the full batch is charged.
    #[test]
    fn create_b20_charges_full_batch_before_reverting_init_call() {
        let admin = Address::repeat_byte(0x11);
        let references = 256;
        let init_call = vec![0xff; 32 * 1024];
        let gas_limit = 1_000_000;
        assert!(init_call.len() as u64 / 32 * CALLDATA_WORD_GAS < gas_limit);
        assert!(references as u64 * (init_call.len() as u64 / 32) * CALLDATA_WORD_GAS > gas_limit);
        let create = aliased_create_b20_calldata(B256::repeat_byte(0x33), references, &init_call);
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for (upgrade, expected) in [
            (BaseUpgrade::Denim, InstructionResult::Revert),
            (BaseUpgrade::Everest, InstructionResult::PrecompileOOG),
        ] {
            assert_calls_on_both_factories(
                upgrade,
                admin,
                gas_limit,
                &[
                    (
                        ActivationRegistryStorage::ADDRESS,
                        activate.clone(),
                        InstructionResult::Return,
                    ),
                    (B20FactoryStorage::ADDRESS, create.clone(), expected),
                ],
            );
        }
    }

    /// A reverting first internal call must not run before the full batch is charged.
    #[test]
    fn announce_charges_full_batch_before_reverting_internal_call() {
        let admin = Address::repeat_byte(0x11);
        let salt = B256::repeat_byte(0x44);
        let (token, _) = B20Variant::Asset.compute_address(admin, salt);
        let references = 256;
        let internal_call = vec![0xff; 32 * 1024];
        let gas_limit = 1_000_000;
        assert!(internal_call.len() as u64 / 32 * CALLDATA_WORD_GAS < gas_limit);
        assert!(
            references as u64 * (internal_call.len() as u64 / 32) * CALLDATA_WORD_GAS > gas_limit
        );
        let activate: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();
        let grant_operator: Bytes =
            IB20::grantRoleCall { role: keccak256("OPERATOR_ROLE"), account: admin }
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
            initCalls: Vec::from([grant_operator]),
        }
        .abi_encode()
        .into();
        let announce = aliased_announce_calldata(references, &internal_call);

        for (upgrade, expected) in [
            (BaseUpgrade::Denim, InstructionResult::Revert),
            (BaseUpgrade::Everest, InstructionResult::PrecompileOOG),
        ] {
            assert_calls_on_both_factories(
                upgrade,
                admin,
                gas_limit,
                &[
                    (
                        ActivationRegistryStorage::ADDRESS,
                        activate.clone(),
                        InstructionResult::Return,
                    ),
                    (B20FactoryStorage::ADDRESS, create.clone(), InstructionResult::Return),
                    (token, announce.clone(), expected),
                ],
            );
        }
    }

    #[test]
    fn test_azul_uses_osaka_p256verify() {
        let p256_addr = *secp256r1::P256VERIFY.address();

        let jovian_set = BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Jovian));
        let azul_set = BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Azul));

        let jovian_p256 =
            jovian_set.precompiles().get(&p256_addr).expect("JOVIAN must have P256VERIFY");
        let azul_p256 = azul_set.precompiles().get(&p256_addr).expect("AZUL must have P256VERIFY");

        // Legacy P256VERIFY costs 3,450 gas. With 5,000 gas it should succeed.
        assert!(
            jovian_p256.execute(&[], 5_000, 0).is_ok(),
            "JOVIAN P256VERIFY must succeed with 5,000 gas (legacy pricing, 3,450 base fee)",
        );

        // Osaka P256VERIFY costs 6,900 gas. With 5,000 gas it must fail with OOG.
        let azul_result = azul_p256.execute(&[], 5_000, 0);
        assert!(
            matches!(&azul_result, Ok(output) if output.halt_reason().is_some()),
            "AZUL P256VERIFY must fail with 5,000 gas (Osaka pricing, 6,900 base fee)",
        );
    }
}
