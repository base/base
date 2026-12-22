//! End-to-end CPU cost of native precompile calls through the Base EVM, normalized per unit of gas.
//!
//! Each arm runs one transaction into a loop contract that `STATICCALL`s a target a fixed number
//! of times. Criterion throughput is set to the transaction's gas used, so the reported
//! elements/second is gas/second: a lower rate for a B-20 arm than for its EVM control means the
//! B-20 call costs more CPU per unit of gas.

use std::hint::black_box;

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_evm::{BaseEvm, BaseSpecId, BaseTransaction, BaseUpgrade, Builder, DefaultBase};
use base_common_precompiles::{
    ActivationFeature, ActivationRegistryStorage, B20FactoryStorage, B20Variant,
    IActivationRegistry, IB20, IB20Asset, IB20Factory, PolicyRegistryStorage,
};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use revm::{
    Context, ExecuteCommitEvm, ExecuteEvm,
    bytecode::Bytecode,
    context::{BlockEnv, CfgEnv, TxEnv},
    database::InMemoryDB,
    primitives::TxKind,
    state::AccountInfo,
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
        let code = Bytes::copy_from_slice(code);
        db.insert_account_info(
            address,
            AccountInfo {
                code_hash: keccak256(&code),
                code: Some(Bytecode::new_raw(code)),
                ..Default::default()
            },
        );
    }

    fn tx(nonce: u64, to: Address, data: Vec<u8>) -> BaseTransaction<TxEnv> {
        BaseTransaction::builder()
            .base(
                TxEnv::builder()
                    .caller(Self::sender())
                    .nonce(nonce)
                    .kind(TxKind::Call(to))
                    .data(data.into())
                    .gas_limit(TX_GAS_LIMIT),
            )
            .build_fill()
    }

    fn loop_calldata(target: Address, forwarded_gas: u64, payload: &[u8]) -> Vec<u8> {
        let mut data = (U256::from(ITERATIONS), target, U256::from(forwarded_gas)).abi_encode();
        data.extend_from_slice(payload);
        data
    }

    /// Builds an Everest EVM with B-20 assets activated, one asset token created, and the loop and
    /// control contracts deployed. Returns the EVM, the next sender nonce, and the token address.
    fn setup() -> (BaseEvm<InMemoryDB, (), alloy_evm::precompiles::PrecompilesMap>, u64, Address) {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            Self::sender(),
            AccountInfo { balance: U256::from(10u128.pow(30)), ..Default::default() },
        );
        Self::insert_code(&mut db, Self::loop_address(), LOOP_CODE);
        Self::insert_code(&mut db, Self::mapping_read_address(), MAPPING_READ_CODE);
        Self::insert_code(&mut db, Self::return_word_address(), RETURN_WORD_CODE);
        Self::insert_code(&mut db, Self::revert_address(), REVERT_CODE);

        let mut evm = Context::base()
            .with_db(db)
            .with_cfg({
                // Everest bills the whole gas limit; disabling the fee charge keeps metered gas,
                // as `eth_estimateGas` does, so throughput reflects the work each arm does.
                let mut cfg = CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest));
                cfg.disable_fee_charge = true;
                cfg
            })
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(1_000u64),
                gas_limit: 1_000_000_000,
                ..Default::default()
            })
            .build_base_with_activation_admin_address(Some(Self::sender()));

        let activate =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() };
        let result = evm
            .transact_commit(Self::tx(0, ActivationRegistryStorage::ADDRESS, activate.abi_encode()))
            .unwrap();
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
            .transact_commit(Self::tx(1, B20FactoryStorage::ADDRESS, create.abi_encode()))
            .unwrap();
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
            let result = evm.transact(direct).unwrap().result;
            assert!(
                result.is_success() && result.output().is_some_and(|out| out.len() >= 32),
                "{name} direct call must return data: {result:?}"
            );
        }

        let data = B20CallBench::loop_calldata(target, forwarded_gas, payload);
        let tx = B20CallBench::tx(nonce, B20CallBench::loop_address(), data);

        let result = evm.transact(tx.clone()).unwrap().result;
        assert!(result.is_success(), "{name} loop failed: {result:?}");
        group.throughput(Throughput::Elements(result.tx_gas_used()));

        group.bench_function(name, |b| {
            b.iter(|| {
                let result = evm.transact(black_box(tx.clone())).unwrap();
                black_box(result);
            });
        });
    }
    group.finish();
}

criterion_group!(benches, b20_call_cost);
criterion_main!(benches);
