//! The check's cost per transaction on one thread, what one check worker can do: a plain
//! EIP-1559 transfer, and the largest EIP-7702 transaction, with about 120 kibibytes of calldata
//! and 15 authorizations. Each is checked once with its sender recovered from the signature and
//! once trusted, as the ingress forwards it.

use std::hint::black_box;

use alloy_consensus::{SignableTransaction, TxEip1559, TxEip7702};
use alloy_eips::{
    BlockNumHash,
    eip2718::Encodable2718,
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::BasePooledTransaction;
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool_check::{Check, CheckConfig, Head, Submission, Validity, test_utils::MemoryState};
use criterion::{Criterion, criterion_group, criterion_main};

const CHAIN_ID: u64 = 8453;
const GWEI: u128 = 1_000_000_000;
const BOB: Address = Address::repeat_byte(0xb0);
/// Calldata of the largest transaction: under the 128 kibibytes a node accepts, encoding included.
const LARGEST_INPUT: usize = 120 * 1024;
/// The most authorizations the check accepts in one transaction.
const AUTHORIZATIONS: u8 = 15;

fn head() -> Head {
    let fees = L1FeeParams {
        l1_base_fee: U256::from(20 * GWEI),
        l1_base_fee_scalar: U256::from(2_269),
        l1_blob_base_fee: Some(U256::from(3 * GWEI)),
        l1_blob_base_fee_scalar: Some(U256::from(1_055_762)),
        da_footprint_gas_scalar: Some(U256::from(400)),
        ..L1FeeParams::default()
    };
    let id = BlockNumHash { number: 10, hash: B256::repeat_byte(0x10) };
    Head::new(id, 1_700_000_000_000, 60_000_000, BaseUpgrade::Jovian, fees).unwrap()
}

fn signer(byte: u8) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
}

fn sign<T>(signer: &PrivateKeySigner, tx: T) -> Bytes
where
    T: SignableTransaction<Signature>,
    alloy_consensus::Signed<T>: Into<BasePooledTransaction>,
{
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    let pooled: BasePooledTransaction = tx.into_signed(signature).into();
    pooled.encoded_2718().into()
}

fn authorization(authority: &PrivateKeySigner) -> SignedAuthorization {
    let authorization = Authorization { chain_id: U256::from(CHAIN_ID), address: BOB, nonce: 0 };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    authorization.into_signed(signature)
}

fn bench_check(c: &mut Criterion) {
    let alice = signer(0xa1);
    let mut state = MemoryState::default();
    state.fund(alice.address(), U256::from(10u128.pow(24)));
    let transfer = sign(
        &alice,
        TxEip1559 {
            chain_id: CHAIN_ID,
            gas_limit: 21_000,
            max_fee_per_gas: 10 * GWEI,
            max_priority_fee_per_gas: GWEI,
            to: TxKind::Call(BOB),
            value: U256::from(1),
            ..TxEip1559::default()
        },
    );
    let largest = sign(
        &alice,
        TxEip7702 {
            chain_id: CHAIN_ID,
            gas_limit: 6_000_000,
            max_fee_per_gas: 10 * GWEI,
            max_priority_fee_per_gas: GWEI,
            to: BOB,
            input: vec![1; LARGEST_INPUT].into(),
            authorization_list: (1..=AUTHORIZATIONS).map(|n| authorization(&signer(n))).collect(),
            ..TxEip7702::default()
        },
    );
    let check = Check::new(CheckConfig::new(CHAIN_ID));
    let head = head();
    let mut group = c.benchmark_group("check");
    for (name, raw) in [("eip1559", &transfer), ("eip7702_largest", &largest)] {
        for (mode, sender) in [("recovered", None), ("trusted", Some(alice.address()))] {
            let submission = Submission { raw: raw.clone(), sender, validity: Validity::default() };
            assert!(check.check(&head, &state, submission.clone()).is_ok(), "{name} is accepted");
            group.bench_function(format!("{name}/{mode}"), |b| {
                b.iter(|| black_box(check.check(&head, &state, submission.clone())));
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_check);
criterion_main!(benches);
