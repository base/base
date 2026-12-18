//! Parity guards for the Base transaction gas primitives, which live in the
//! engine-neutral `base-common-base-tx` crate and are re-exported here.
//!
//! These checks pin the engine-neutral schedule and metering against `evm2`'s
//! canonical gas constants and calldata token counter.

use alloy_primitives::{Address, Bytes};
use base_common_consensus::{TxBase, TxBaseConstants, TxBaseSigned};
use base_execution_base_tx::{IntrinsicGas, TxBaseGasSchedule};
use evm2::{SpecId, Version, interpreter::gas};

/// The schedule is built on the EIP-2929/EIP-2028 EVM primitives. This is a
/// drift tripwire, not an invariant: if `evm2` reprices a primitive (e.g. via
/// a hardfork), this fails so the schedule (and the EIP) can be re-decided
/// deliberately rather than the change being adopted silently.
#[test]
fn gas_primitives_match_evm_reference() {
    assert_eq!(TxBaseGasSchedule::COLD_SLOAD, u64::from(gas::COLD_SLOAD_COST));
    assert_eq!(TxBaseGasSchedule::WARM_SLOAD, u64::from(gas::WARM_STORAGE_READ_COST));
    assert_eq!(TxBaseGasSchedule::SSTORE_SET, u64::from(gas::SSTORE_SET));
    assert_eq!(TxBaseGasSchedule::COLD_ACCOUNT_ACCESS, u64::from(gas::COLD_ACCOUNT_ACCESS_COST));
    // `SSTORE_RESET` (5,000) bundles the cold SLOAD; the warm-only reset
    // component is `WARM_SSTORE_RESET` (2,900), which the schedule's composites
    // add on top of `COLD_SLOAD` separately.
    assert_eq!(TxBaseGasSchedule::SSTORE_RESET, u64::from(gas::WARM_SSTORE_RESET));
    // A zero byte is one standard calldata token; a non-zero byte is the EIP-2028
    // (Istanbul) cost, not the EIP-7623 floor token.
    assert_eq!(TxBaseGasSchedule::TX_DATA_ZERO_BYTE, u64::from(gas::STANDARD_TOKEN_COST));
    assert_eq!(
        TxBaseGasSchedule::TX_DATA_NONZERO_BYTE,
        u64::from(gas::STANDARD_TOKEN_COST * gas::NON_ZERO_BYTE_MULTIPLIER_ISTANBUL),
    );
    // The EIP-7623 per-token floor a Base transaction pays over its serialized
    // payload, pinned to `TOTAL_COST_FLOOR_PER_TOKEN`.
    assert_eq!(
        TxBaseGasSchedule::TX_TOTAL_COST_FLOOR_PER_TOKEN,
        u64::from(gas::TOTAL_COST_FLOOR_PER_TOKEN),
    );
    assert_eq!(TxBaseGasSchedule::CODE_DEPOSIT_PER_BYTE, u64::from(gas::CODEDEPOSIT));

    // The Base transaction `nonce_key_cost` composites these primitives reproduce.
    assert_eq!(
        TxBaseGasSchedule::NONCE_KEY_FIRST_USE_COST,
        u64::from(gas::COLD_SLOAD_COST + gas::SSTORE_SET),
    );
    assert_eq!(
        TxBaseGasSchedule::NONCE_KEY_EXISTING_COST,
        u64::from(gas::COLD_SLOAD_COST + gas::WARM_SSTORE_RESET),
    );
    // Nonce-free ring-buffer cost: 2 cold SLOADs + 1 warm SLOAD + 3 warm SSTORE
    // resets = 13,000 gas.
    assert_eq!(
        TxBaseGasSchedule::NONCE_FREE_COST,
        u64::from(
            2 * gas::COLD_SLOAD_COST + gas::WARM_STORAGE_READ_COST + 3 * gas::WARM_SSTORE_RESET,
        ),
    );
    assert_eq!(TxBaseGasSchedule::NONCE_FREE_COST, 13_000);
}

/// `payload` and `payload_floor` count tokens by hand (one per zero byte, four
/// per non-zero byte). This pins that count to `evm2`'s calldata token counter
/// over the same metered bytes, so a change to either formula fails here.
#[test]
fn payload_token_count_matches_evm_reference() {
    let mut metadata = vec![0u8; 40];
    metadata.extend((1..=200u8).collect::<Vec<_>>());
    let tx = TxBase {
        chain_id: 8453,
        gas_limit: 1_000_000,
        max_fee_per_gas: 1,
        metadata: Bytes::from(metadata),
        payer: Some(Address::repeat_byte(0x22)),
        ..Default::default()
    };
    let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
    payer_auth.extend([0xabu8; 65]);
    let signed = TxBaseSigned::new(tx, Bytes::from(vec![0xcdu8; 65]), Bytes::from(payer_auth));

    let gas = IntrinsicGas::compute(&signed, Address::repeat_byte(0x11));
    let mut metered = Vec::new();
    signed.tx().encode_metered_payload(&mut metered);
    let (tokens, floor_tokens) =
        Version::base(SpecId::OSAKA).gas_params.tx_calldata_tokens(&metered);
    assert_eq!(gas.payload, tokens * u64::from(gas::STANDARD_TOKEN_COST));
    assert_eq!(gas.payload_floor, floor_tokens * u64::from(gas::TOTAL_COST_FLOOR_PER_TOKEN));
}
