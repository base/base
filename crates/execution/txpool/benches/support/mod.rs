//! Pool and transaction builders shared by the txpool benches.

use alloy_consensus::{SignableTransaction, TxEip1559, transaction::SignerRecoverable};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::BaseTxEnvelope;
use base_execution_txpool::{BasePooledTransaction, ValidityOperator, ValidityPredicate};
use reth_provider::test_utils::ExtendedAccount;

pub(crate) mod pool;
use pool::Client;

const ONE_ETHER: u64 = 1_000_000_000_000_000_000;

pub(crate) fn funded_signer(client: &Client) -> PrivateKeySigner {
    let signer = PrivateKeySigner::random();
    client.add_account(signer.address(), ExtendedAccount::new(0, U256::from(ONE_ETHER)));
    signer
}

pub(crate) fn standard(signer: &PrivateKeySigner, nonce: u64, tip: u128) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: pool::chain_id(),
        nonce,
        gas_limit: 50_000,
        max_fee_per_gas: 1_000,
        max_priority_fee_per_gas: tip,
        to: TxKind::Call(Address::repeat_byte(0xEE)),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
    let recovered = envelope.clone().try_into_recovered().unwrap();
    BasePooledTransaction::new(recovered, envelope.encode_2718_len())
}

/// A validity transaction whose predicate holds for the next thousand blocks, so it rests in
/// the validity pool for the whole measurement.
pub(crate) fn validity(signer: &PrivateKeySigner, nonce: u64, tip: u128) -> BasePooledTransaction {
    standard(signer, nonce, tip).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from(1_000),
    }])
}
