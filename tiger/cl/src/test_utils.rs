//! Signed unsafe payloads for the gossip tests, encoded exactly as libp2p gossips them.

use alloy_consensus::{Block, EMPTY_OMMER_ROOT_HASH, Header, proofs};
use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
use alloy_primitives::{Address, B256, Signature, keccak256};
use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
use base_common_consensus::{BaseTxEnvelope, TxDeposit};
use base_common_genesis::{BaseUpgradeConfig, RollupConfig, UpgradeConfig};
use base_common_rpc_types_engine::{
    BaseExecutionPayload, BaseExecutionPayloadV4, NetworkPayloadEnvelope, PayloadHash,
};
use base_protocol::BaseTimeUpdateTx;
use k256::ecdsa::SigningKey;

/// Base mainnet's chain id, which the test configs use.
pub const CHAIN_ID: u64 = 8453;

/// The test sequencer's secret key.
pub const SEQUENCER_KEY: [u8; 32] = [7; 32];

/// The address of a secret key.
pub fn address(secret: [u8; 32]) -> Address {
    let key = SigningKey::from_bytes(&secret.into()).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
}

/// A rollup config on chain 8453 with Canyon at 100, Ecotone at 200, Isthmus at 300 and Jovian
/// and Denim as given.
pub fn rollup_config(jovian: Option<u64>, denim: Option<u64>) -> RollupConfig {
    RollupConfig {
        l2_chain_id: CHAIN_ID.into(),
        block_time: 2,
        upgrades: UpgradeConfig {
            canyon_time: Some(100),
            ecotone_time: Some(200),
            isthmus_time: Some(300),
            jovian_time: jovian,
            base: BaseUpgradeConfig { denim, ..Default::default() },
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A block with the header fields payload version `version` (1 to 4) carries, at `number` and
/// `timestamp`, with `transactions`. `extra` varies the hash.
pub fn block(
    version: u8,
    number: u64,
    timestamp: u64,
    transactions: Vec<BaseTxEnvelope>,
    extra: u8,
) -> Block<BaseTxEnvelope> {
    let mut header = Header {
        number,
        timestamp,
        base_fee_per_gas: Some(1),
        gas_limit: 30_000_000,
        ommers_hash: EMPTY_OMMER_ROOT_HASH,
        extra_data: vec![extra].into(),
        transactions_root: proofs::calculate_transaction_root(&transactions),
        ..Default::default()
    };
    let withdrawals = (version >= 2).then(|| Vec::new().into());
    if version >= 2 {
        header.withdrawals_root = Some(proofs::calculate_withdrawals_root(&[]));
    }
    if version >= 3 {
        header.blob_gas_used = Some(0);
        header.excess_blob_gas = Some(0);
        header.parent_beacon_block_root = Some(B256::repeat_byte(0x11));
    }
    if version >= 4 {
        header.requests_hash = Some(EMPTY_REQUESTS_HASH);
    }
    Block { header, body: alloy_consensus::BlockBody { transactions, ommers: Vec::new(), withdrawals } }
}

/// The deposits a Denim block at `number` starts with: an L1 info stand-in and the `BaseTime`
/// update for `millis`.
pub fn denim_transactions(number: u64, millis: u16) -> Vec<BaseTxEnvelope> {
    vec![
        BaseTxEnvelope::from(TxDeposit::default()),
        BaseTimeUpdateTx::new(millis).unwrap().into_deposit_tx(number).into(),
    ]
}

/// `block` as a payload envelope of `version`, signed by `secret` for chain 8453, encoded as
/// libp2p gossips it.
pub fn signed(version: u8, block: &Block<BaseTxEnvelope>, secret: [u8; 32]) -> Vec<u8> {
    let payload = match version {
        1 => BaseExecutionPayload::V1(ExecutionPayloadV1::from_block_slow(block)),
        2 => BaseExecutionPayload::V2(ExecutionPayloadV2::from_block_slow(block)),
        3 => BaseExecutionPayload::V3(ExecutionPayloadV3::from_block_slow(block)),
        _ => BaseExecutionPayload::V4(BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
            ExecutionPayloadV3::from_block_slow(block),
            block.header.withdrawals_root.unwrap(),
        )),
    };
    let mut envelope = NetworkPayloadEnvelope {
        payload,
        signature: Signature::test_signature(),
        payload_hash: PayloadHash(B256::ZERO),
        parent_beacon_block_root: block.header.parent_beacon_block_root,
    };
    let unsigned = encode(version, &envelope);
    let hash = decode(version, &unsigned).payload_hash;
    let key = SigningKey::from_bytes(&secret.into()).unwrap();
    let (signature, recovery) =
        key.sign_prehash_recoverable(hash.signature_message(CHAIN_ID).as_slice()).unwrap();
    envelope.signature = Signature::from_signature_and_parity(signature, recovery.is_y_odd());
    encode(version, &envelope)
}

fn encode(version: u8, envelope: &NetworkPayloadEnvelope) -> Vec<u8> {
    match version {
        1 => envelope.encode_v1(),
        2 => envelope.encode_v2(),
        3 => envelope.encode_v3(),
        _ => envelope.encode_v4(),
    }
    .unwrap()
}

fn decode(version: u8, data: &[u8]) -> NetworkPayloadEnvelope {
    match version {
        1 => NetworkPayloadEnvelope::decode_v1(data),
        2 => NetworkPayloadEnvelope::decode_v2(data),
        3 => NetworkPayloadEnvelope::decode_v3(data),
        _ => NetworkPayloadEnvelope::decode_v4(data),
    }
    .unwrap()
}
