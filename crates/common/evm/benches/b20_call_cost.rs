//! End-to-end CPU cost of native precompile calls through the Base EVM2 engine, normalized per
//! unit of gas.
//!
//! Each arm runs one transaction into a loop contract that `STATICCALL`s a target a fixed number
//! of times. Criterion throughput is set to the transaction's gas used, so the reported
//! elements/second is gas/second: a lower rate for a B-20 arm than for its EVM control means the
//! B-20 call costs more CPU per unit of gas.

use std::hint::black_box;

use alloy_consensus::{SignableTransaction, TxEip1559, transaction::Recovered};
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_evm::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationFeature, ActivationRegistryStorage, B20FactoryStorage, B20Variant,
    IActivationRegistry, IB20, IB20Asset, IB20Factory, PolicyRegistryStorage,
};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use evm2::{
    AccountInfo, Evm, EvmFeatures, ExecutionConfig, Version, bytecode::Bytecode, env::BlockEnv,
    ethereum::TxEnvelope, evm::InMemoryDB,
};

/// Calldata layout: `iterations | target | forwarded gas | payload`. Copies the payload to memory
/// once, then `STATICCALL`s the target `iterations` times, ignoring each call's success flag.
const LOOP_CODE: &[u8] = &[
    0x60, 0x60, 0x36, 0x03, 0x80, 0x60, 0x60, 0x60, 0x00, 0x37, 0x60, 0x00, 0x35, 0x5b, 0x80, 0x15,
    0x60, 0x2a, 0x57, 0x60, 0x20, 0x61, 0x10, 0x00, 0x83, 0x60, 0x00, 0x60, 0x20, 0x35, 0x60, 0x40,
    0x35, 0xfa, 0x50, 0x60, 0x01, 0x90, 0x03, 0x60, 0x0d, 0x56, 0x5b, 0x00,
];

/// EVM analogue of `balanceOf(address)`: one mapping-slot `SLOAD`, returned as a word.
const MAPPING_READ_CODE: &[u8] = &[
    0x60, 0x04, 0x35, 0x60, 0x00, 0x52, 0x60, 0x00, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0x20,
    0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];

/// EVM contract that returns one zero word and does nothing else.
const RETURN_WORD_CODE: &[u8] = &[0x60, 0x20, 0x60, 0x00, 0xf3];

/// EVM contract that reverts with empty data, the EVM analogue of an empty native precompile call.
const REVERT_CODE: &[u8] = &[0x60, 0x00, 0x80, 0xfd];

const ITERATIONS: u64 = 1_000;
const TX_GAS_LIMIT: u64 = 10_000_000;
const ALL_GAS: u64 = u64::MAX >> 1;

struct B20CallBench;

impl B20CallBench {
    const fn sender() -> Address {
        Address::repeat_byte(0xaa)
    }

    const fn loop_address() -> Address {
        Address::repeat_byte(0x10)
    }

    const fn mapping_read_address() -> Address {
        Address::repeat_byte(0x11)
    }

    const fn return_word_address() -> Address {
        Address::repeat_byte(0x12)
    }

    const fn revert_address() -> Address {
        Address::repeat_byte(0x13)
    }

    fn insert_code(db: &mut InMemoryDB, address: Address, code: &[u8]) {
        let bytecode = Bytecode::new_raw(Bytes::copy_from_slice(code));
        db.insert_account_info(
            &address,
            AccountInfo {
                code_hash: bytecode.hash_slow(),
                code: Some(bytecode),
                ..Default::default()
            },
        );
    }

    fn tx(nonce: u64, to: Address, data: Vec<u8>) -> Recovered<BaseTxEnvelope> {
        let tx = TxEip1559 {
            chain_id: 1,
            nonce,
            gas_limit: TX_GAS_LIMIT,
            max_fee_per_gas: 0,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(to),
            value: U256::ZERO,
            input: data.into(),
            access_list: Default::default(),
        };
        let enveloped = tx.clone().into_signed(Signature::test_signature()).encoded_2718().into();
        Recovered::new_unchecked(
            BaseTxEnvelope::standard(TxEnvelope::Eip1559(tx), enveloped),
            Self::sender(),
        )
    }

    fn loop_calldata(target: Address, forwarded_gas: u64, payload: &[u8]) -> Vec<u8> {
        let mut data = (U256::from(ITERATIONS), target, U256::from(forwarded_gas)).abi_encode();
        data.extend_from_slice(payload);
        data
    }

    /// Builds an Everest EVM2 with B-20 assets activated, one asset token created, and the loop
    /// and control contracts deployed. Returns the EVM, the next sender nonce, and the token
    /// address.
    fn setup() -> (Evm<'static, BaseEvmTypes>, u64, Address) {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &Self::sender(),
            AccountInfo { balance: U256::from(10u128.pow(30)), ..Default::default() },
        );
        Self::insert_code(&mut db, Self::loop_address(), LOOP_CODE);
        Self::insert_code(&mut db, Self::mapping_read_address(), MAPPING_READ_CODE);
        Self::insert_code(&mut db, Self::return_word_address(), RETURN_WORD_CODE);
        Self::insert_code(&mut db, Self::revert_address(), REVERT_CODE);

        let spec = BaseSpecId::new(BaseUpgrade::Everest);
        // Everest bills the whole gas limit; disabling the fee charge keeps metered gas, as
        // `eth_estimateGas` does, so throughput reflects the work each arm does.
        let mut version = Version::new(spec.into());
        version.features.remove(EvmFeatures::FEE_CHARGE);
        let block = BlockEnv::<BaseEvmTypes> {
            number: U256::from(1u64),
            timestamp: U256::from(1_000u64),
            gas_limit: U256::from(1_000_000_000u64),
            ..Default::default()
        };
        let mut evm = Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            db,
            BaseEvmTypes::native_precompiles(spec, Some(Self::sender())),
        );

        let activate =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() };
        let result = evm
            .transact(&Self::tx(0, ActivationRegistryStorage::ADDRESS, activate.abi_encode()))
            .unwrap()
            .commit();
        assert!(result.is_success(), "activation failed: {result:?}");

        let salt = B256::repeat_byte(0x22);
        let params = IB20Factory::B20AssetCreateParams {
            version: B20Variant::Asset.supported_version(),
            name: "Bench Asset".to_string(),
            symbol: "BENCH".to_string(),
            initialAdmin: Self::sender(),
            decimals: 6,
        };
        let create = IB20Factory::createB20Call {
            variant: IB20Factory::B20Variant::ASSET,
            salt,
            params: params.abi_encode().into(),
            initCalls: Vec::new(),
        };
        let result = evm
            .transact(&Self::tx(1, B20FactoryStorage::ADDRESS, create.abi_encode()))
            .unwrap()
            .commit();
        assert!(result.is_success(), "createB20 failed: {result:?}");

        let (token, _) = B20Variant::Asset.compute_address(Self::sender(), salt);
        (evm, 2, token)
    }
}

fn b20_call_cost(c: &mut Criterion) {
    let (mut evm, nonce, token) = B20CallBench::setup();
    let balance_of = IB20::balanceOfCall { account: B20CallBench::sender() }.abi_encode();
    let to_raw_balance =
        IB20Asset::toRawBalanceCall { scaledBalance: U256::from(1_000_000u64) }.abi_encode();

    let eip712_domain = IB20::eip712DomainCall {}.abi_encode();

    let arms: [(&str, Address, u64, &[u8]); 12] = [
        ("b20_balance_of", token, ALL_GAS, &balance_of),
        ("b20_eip712_domain", token, ALL_GAS, &eip712_domain),
        ("b20_to_raw_balance", token, ALL_GAS, &to_raw_balance),
        ("b20_zero_gas", token, 0, &balance_of),
        ("evm_mapping_read", B20CallBench::mapping_read_address(), ALL_GAS, &balance_of),
        ("evm_return_word", B20CallBench::return_word_address(), ALL_GAS, &balance_of),
        // Empty calldata reverts after the per-call setup and calldata charge, with no selector work.
        ("empty_b20_asset", token, ALL_GAS, &[]),
        ("empty_b20_factory", B20FactoryStorage::ADDRESS, ALL_GAS, &[]),
        ("empty_policy_registry", PolicyRegistryStorage::ADDRESS, ALL_GAS, &[]),
        ("empty_activation_registry", ActivationRegistryStorage::ADDRESS, ALL_GAS, &[]),
        ("empty_zero_gas", PolicyRegistryStorage::ADDRESS, 0, &[]),
        ("evm_revert", B20CallBench::revert_address(), ALL_GAS, &[]),
    ];

    let mut group = c.benchmark_group("b20_call_cost_per_gas");
    for (name, target, forwarded_gas, payload) in arms {
        if forwarded_gas == ALL_GAS && !payload.is_empty() {
            let direct = B20CallBench::tx(nonce, target, payload.to_vec());
            let result = evm.call_tx(&direct).unwrap();
            assert!(
                result.is_success() && result.output.len() >= 32,
                "{name} direct call must return data: {result:?}"
            );
        }

        let data = B20CallBench::loop_calldata(target, forwarded_gas, payload);
        let tx = B20CallBench::tx(nonce, B20CallBench::loop_address(), data);

        let result = evm.call_tx(&tx).unwrap();
        assert!(result.is_success(), "{name} loop failed: {result:?}");
        group.throughput(Throughput::Elements(result.tx_gas_used()));

        group.bench_function(name, |b| {
            b.iter(|| {
                let result = evm.call_tx(black_box(&tx)).unwrap();
                let _ = black_box(result);
            });
        });
    }
    group.finish();
}

criterion_group!(benches, b20_call_cost);
criterion_main!(benches);
