//! Property test: [`Check::shape`] and [`Check::check`] never panic, whatever they are given.
//!
//! The inputs are arbitrary bytes, and valid encodings of every poolable type (legacy without a
//! chain id, EIP-2930, EIP-1559, EIP-7702, and Base transactions with a payer, a coinbase tip, a
//! delegation, a nonce channel or no nonce, at gas zero and nonce `u64::MAX`) truncated, cut or
//! with bytes flipped or inserted. The predicates have arbitrary masks, values and comparisons,
//! the signature over them is arbitrary, the policy is extreme (no byte allowed, no gas allowed,
//! the largest minimum tip), the head sits at the ends of every range with extreme L1 fee
//! parameters, and the state reads `U256::MAX`, `u64::MAX` or zero everywhere, with any code.
//!
//! Both are called plainly, with no `catch_unwind`: a panic fails the case. The pool actor runs
//! the check under `catch_unwind`, so a panic here would refuse a transaction as an internal
//! error, and this test keeps that net unused.

use std::sync::OnceLock;

use alloy_consensus::{SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxLegacy};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718, eip7702::Authorization};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::{
    AccountChange, BasePooledTransaction, Call, Delegation, Predeploys, TxBase, TxBaseConstants,
    TxBaseSigned,
};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, CodeHash, Op, StorageSlot};
use base_mempool_check::{
    Check, CheckConfig, Head, Predicate, State, StateError, Submission, Validity,
    ValiditySignatureMode,
};
use proptest::prelude::*;

const CHAIN_ID: u64 = 8453;

fn signer(byte: u8) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
}

/// The proptest configuration: 512 cases, or `PROPTEST_CASES`.
fn config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES").ok().and_then(|cases| cases.parse().ok());
    ProptestConfig { cases: cases.unwrap_or(512), ..ProptestConfig::default() }
}

fn k1(key: &PrivateKeySigner, hash: B256) -> Vec<u8> {
    key.sign_hash_sync(&hash).unwrap().as_bytes().to_vec()
}

fn base(tx: TxBase, payer: Option<&PrivateKeySigner>) -> BasePooledTransaction {
    let key = signer(0x11);
    let sender_auth = k1(&key, tx.sender_signature_hash());
    let payer_auth = payer.map_or_else(Vec::new, |payer| {
        let signature = k1(payer, tx.payer_signature_hash(key.address()));
        [TxBaseConstants::K1_AUTHENTICATOR.as_slice(), &signature].concat()
    });
    BasePooledTransaction::Base(TxBaseSigned::new(tx, sender_auth.into(), payer_auth.into()))
}

/// Valid encodings of every poolable type, signed once per test binary.
fn corpus() -> &'static [Bytes] {
    static CORPUS: OnceLock<Vec<Bytes>> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let key = signer(0x11);
        let payer = signer(0x22);
        let sign = |hash: B256| key.sign_hash_sync(&hash).unwrap();
        let to = TxKind::Call(Address::repeat_byte(0x99));
        let mut txs = Vec::new();
        for (nonce, gas_limit) in [(0, 21_000), (u64::MAX, 0), (3, u64::MAX), (1, 1_000_000)] {
            let legacy = TxLegacy {
                chain_id: (nonce != 0).then_some(CHAIN_ID),
                nonce,
                gas_price: 10,
                gas_limit,
                to,
                ..Default::default()
            };
            let signature = sign(legacy.signature_hash());
            txs.push(BasePooledTransaction::Legacy(legacy.into_signed(signature)));
            let eip2930 = TxEip2930 {
                chain_id: CHAIN_ID,
                nonce,
                gas_price: u128::MAX,
                gas_limit,
                to: TxKind::Create,
                input: vec![0x60; 64].into(),
                ..Default::default()
            };
            let signature = sign(eip2930.signature_hash());
            txs.push(BasePooledTransaction::Eip2930(eip2930.into_signed(signature)));
            let eip1559 = TxEip1559 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: u128::MAX,
                max_priority_fee_per_gas: u128::MAX,
                to,
                value: U256::MAX,
                ..Default::default()
            };
            let signature = sign(eip1559.signature_hash());
            txs.push(BasePooledTransaction::Eip1559(eip1559.into_signed(signature)));
            let authorization = Authorization {
                chain_id: U256::from(CHAIN_ID),
                address: Address::repeat_byte(0x42),
                nonce,
            };
            let auth_signature = sign(authorization.signature_hash());
            let eip7702 = TxEip7702 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 1,
                to: Address::repeat_byte(0x99),
                authorization_list: vec![authorization.into_signed(auth_signature)],
                ..Default::default()
            };
            let signature = sign(eip7702.signature_hash());
            txs.push(BasePooledTransaction::Eip7702(eip7702.into_signed(signature)));
            for (key, payer, delegate) in [
                (U256::ZERO, None, true),
                (U256::from(7), Some(&payer), false),
                (TxBaseConstants::NONCE_KEY_MAX, Some(&payer), false),
                (U256::MAX - U256::from(1), None, false),
            ] {
                let tx = TxBase {
                    chain_id: CHAIN_ID,
                    nonce_key: key,
                    nonce_sequence: if key == TxBaseConstants::NONCE_KEY_MAX { 0 } else { nonce },
                    valid_after: 1,
                    valid_before: u64::MAX,
                    max_priority_fee_per_gas: 1,
                    max_fee_per_gas: u128::MAX,
                    gas_limit,
                    account_changes: if delegate {
                        vec![AccountChange::Delegation(Delegation { target: Address::ZERO })]
                    } else {
                        Vec::new()
                    },
                    calls: vec![
                        vec![Call {
                            to: Predeploys::SEQUENCER_FEE_VAULT,
                            value: U256::MAX,
                            data: Bytes::new(),
                        }],
                        vec![Call {
                            to: Address::repeat_byte(0x99),
                            value: U256::ZERO,
                            data: vec![1; 40].into(),
                        }],
                    ],
                    payer: payer.map(PrivateKeySigner::address),
                    ..Default::default()
                };
                txs.push(base(tx, payer));
            }
        }
        txs.iter().map(|tx| tx.encoded_2718().into()).collect()
    })
}

/// Bytes to submit: arbitrary, or a valid encoding mutated.
fn raw() -> impl Strategy<Value = Bytes> {
    let mutated = (
        0..corpus().len(),
        prop_oneof![4 => Just(0u8), 4 => 1u8..5],
        any::<prop::sample::Index>(),
        any::<u8>(),
    )
        .prop_map(|(index, mutation, at, byte)| {
            let mut bytes = corpus()[index].to_vec();
            let at = at.index(bytes.len() + 1);
            match mutation {
                0 => {}
                1 => bytes.truncate(at),
                2 => {
                    if let Some(held) = bytes.get_mut(at) {
                        *held ^= byte | 1;
                    }
                }
                3 => bytes.insert(at, byte),
                _ => {
                    bytes.drain(..at.min(bytes.len()));
                }
            }
            Bytes::from(bytes)
        });
    prop_oneof![
        1 => prop::collection::vec(any::<u8>(), 0..600).prop_map(Bytes::from),
        4 => mutated,
    ]
}

fn word() -> impl Strategy<Value = U256> {
    prop_oneof![
        Just(U256::ZERO),
        Just(U256::from(1)),
        Just(U256::MAX),
        Just(U256::from(u64::MAX)),
        Just(U256::from(0xff) << 248),
        any::<[u8; 32]>().prop_map(U256::from_be_bytes),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge),]
}

fn predicate() -> impl Strategy<Value = Predicate> {
    let address = any::<[u8; 20]>().prop_map(Address::from);
    prop_oneof![
        (address.clone(), op(), word()).prop_map(|(address, op, value)| Predicate::Balance {
            address,
            op,
            value
        }),
        (address.clone(), op(), word()).prop_map(|(address, op, value)| Predicate::Nonce {
            address,
            op,
            value
        }),
        (address, word(), word(), op(), word()).prop_map(|(address, slot, mask, op, value)| {
            Predicate::Storage { address, slot, mask, op, value }
        }),
        (op(), word()).prop_map(|(op, value)| Predicate::BlockNumber { op, value }),
        (op(), word()).prop_map(|(op, value)| Predicate::FlashblockIndex { op, value }),
    ]
}

fn submission() -> impl Strategy<Value = Submission> {
    (
        raw(),
        prop::option::weighted(
            0.2,
            prop_oneof![Just(signer(0x11).address()), any::<[u8; 20]>().prop_map(Address::from),],
        ),
        prop_oneof![
            2 => Just(Vec::new()),
            1 => prop::collection::vec(predicate(), 1..6),
            2 => (prop::collection::vec(predicate(), 0..3), any::<u8>()).prop_map(
                |(mut predicates, ahead)| {
                    let value = U256::from(u64::from(ahead) % 4);
                    predicates.push(Predicate::BlockNumber { op: Op::Le, value });
                    predicates
                }
            ),
        ],
        prop::option::weighted(0.1, (word(), word(), any::<bool>())),
    )
        .prop_map(|(raw, sender, predicates, signature)| Submission {
            raw,
            sender,
            validity: Validity {
                predicates,
                signature: signature.map(|(r, s, parity)| Signature::new(r, s, parity)),
            },
        })
}

fn check_config() -> impl Strategy<Value = CheckConfig> {
    (
        prop_oneof![8 => Just(CHAIN_ID), 1 => any::<u64>()],
        prop_oneof![
            1 => Just(0usize),
            1 => Just(64usize),
            8 => Just(CheckConfig::DEFAULT_MAX_TX_BYTES),
        ],
        prop_oneof![4 => Just(None), 1 => Just(Some(0u64)), 1 => Just(Some(u64::MAX))],
        prop_oneof![4 => Just(0u128), 1 => Just(u128::MAX)],
        prop_oneof![
            4 => Just(ValiditySignatureMode::Off),
            1 => Just(ValiditySignatureMode::VerifyIfPresent),
            1 => Just(ValiditySignatureMode::Required),
        ],
    )
        .prop_map(|(chain_id, max_tx_bytes, max_tx_gas, min_priority_fee, signature_mode)| {
            CheckConfig { chain_id, max_tx_bytes, max_tx_gas, min_priority_fee, signature_mode }
        })
}

/// A head at the ends of every range. A head whose L1 fees cannot be priced does not exist.
fn head() -> impl Strategy<Value = Option<Head>> {
    let extreme = prop_oneof![Just(0u64), Just(1u64), Just(30_000_000u64), Just(u64::MAX)];
    (
        (extreme.clone(), extreme.clone(), extreme),
        prop::sample::select(BaseUpgrade::EXECUTION_VARIANTS.to_vec()),
        (word(), word(), word(), word(), word(), word(), word()),
        prop::bool::weighted(0.1),
    )
        .prop_map(|((number, timestamp_ms, gas_limit), upgrade, fees, empty)| {
            let fees = L1FeeParams {
                l1_base_fee: fees.0,
                l1_fee_overhead: Some(fees.1),
                l1_base_fee_scalar: fees.2,
                l1_blob_base_fee: Some(fees.3),
                l1_blob_base_fee_scalar: Some(fees.4),
                operator_fee_scalar: Some(fees.5),
                operator_fee_constant: Some(fees.6),
                empty_ecotone_scalars: empty,
                da_footprint_gas_scalar: Some(fees.0),
            };
            let id = BlockNumHash { number, hash: B256::repeat_byte(1) };
            Head::new(id, timestamp_ms, gas_limit, upgrade, fees).ok()
        })
}

/// A state that reads the same extreme value everywhere, with the same code on every account.
#[derive(Debug, Clone)]
struct Extreme {
    balance: U256,
    nonce: u64,
    storage: U256,
    code: Bytes,
}

impl State for Extreme {
    fn account(&self, _address: Address) -> Result<AccountState, StateError> {
        let code_hash = if self.code.is_empty() { B256::ZERO } else { keccak256(&self.code) };
        Ok(AccountState {
            balance: self.balance,
            nonce: self.nonce,
            code_hash: CodeHash::new(code_hash),
        })
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Ok(self.code.clone())
    }

    fn storage(&self, _slot: StorageSlot) -> Result<U256, StateError> {
        Ok(self.storage)
    }
}

fn state() -> impl Strategy<Value = Extreme> {
    let code = prop_oneof![
        Just(Bytes::new()),
        Just(Bytes::from(
            [&TxBaseConstants::DELEGATION_INDICATOR_PREFIX[..], &[0x42; 20]].concat()
        )),
        Just(Bytes::from_static(&[0xef, 0x01, 0x00])),
        prop::collection::vec(any::<u8>(), 0..40).prop_map(Bytes::from),
    ];
    (
        prop_oneof![Just(U256::ZERO), Just(U256::MAX), Just(U256::from(u64::MAX))],
        prop_oneof![Just(0u64), Just(u64::MAX), Just(u64::MAX - 1)],
        word(),
        code,
    )
        .prop_map(|(balance, nonce, storage, code)| Extreme { balance, nonce, storage, code })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn check_never_panics(
        submission in submission(),
        config in check_config(),
        head in head(),
        state in state(),
    ) {
        let check = Check::new(config);
        let _ = check.shape(&submission);
        if let Some(head) = head {
            let _ = check.check(&head, &state, submission);
        }
    }
}
