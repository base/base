//! Shared helpers for Beryl precompile action tests.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolValue;

use crate::env::BerylTestEnv;

/// Expected output for a staticcall probe invocation.
pub(crate) struct StaticcallCase {
    label: &'static str,
    input: Vec<u8>,
    expected_word: U256,
    expected_returndata: Vec<u8>,
}

impl StaticcallCase {
    /// Creates a staticcall case from full expected ABI returndata.
    pub(crate) fn returndata(
        label: &'static str,
        input: Vec<u8>,
        expected_returndata: Vec<u8>,
    ) -> Self {
        let mut word = [0u8; 32];
        let copied = expected_returndata.len().min(word.len());
        word[..copied].copy_from_slice(&expected_returndata[..copied]);
        Self { label, input, expected_word: U256::from_be_bytes(word), expected_returndata }
    }

    /// Creates a staticcall case for a single-word ABI value.
    pub(crate) fn word(label: &'static str, input: Vec<u8>, expected_word: U256) -> Self {
        Self::returndata(label, input, expected_word.abi_encode())
    }

    /// Creates a staticcall case for a `bytes32` ABI value.
    pub(crate) fn bytes32(label: &'static str, input: Vec<u8>, expected: B256) -> Self {
        Self::returndata(label, input, expected.abi_encode())
    }

    /// Creates a staticcall case for a dynamic string ABI value.
    pub(crate) fn string(label: &'static str, input: Vec<u8>, expected: &str) -> Self {
        Self::returndata(label, input, expected.to_string().abi_encode())
    }
}

/// Deploys one staticcall probe per case in one block, executes every case in the next block,
/// and asserts the full returndata payload of each.
pub(crate) async fn assert_staticcall_cases(
    env: &mut BerylTestEnv,
    target: Address,
    cases: Vec<StaticcallCase>,
) {
    let (probes, deployments): (Vec<_>, Vec<_>) =
        cases.iter().map(|_| env.deploy_staticcall_probe_tx(target)).unzip();

    let deploy_block = env.build_block(deployments).await;
    for index in 0..cases.len() {
        assert!(
            env.user_tx_succeeded(&deploy_block, index),
            "staticcall probe deployment {index} must succeed"
        );
    }

    let calls = probes
        .iter()
        .zip(&cases)
        .map(|(probe, case)| env.call_staticcall_probe_tx(*probe, Bytes::from(case.input.clone())))
        .collect();
    let call_block = env.build_block(calls).await;

    for (index, (probe, case)) in probes.iter().zip(&cases).enumerate() {
        assert!(
            env.user_tx_succeeded(&call_block, index),
            "{} probe transaction must succeed",
            case.label
        );
        assert!(env.probe_call_succeeded(*probe), "{} staticcall must succeed", case.label);
        assert_eq!(
            env.probe_return_word(*probe),
            case.expected_word,
            "{} staticcall must return the expected first word",
            case.label
        );
        assert_eq!(
            env.probe_return_size(*probe),
            U256::from(case.expected_returndata.len()),
            "{} staticcall must return the expected byte length",
            case.label
        );
        assert_eq!(
            env.probe_return_hash(*probe),
            keccak256(&case.expected_returndata),
            "{} staticcall must return the expected ABI payload",
            case.label
        );
    }
}

/// ABI-encodes an address as a returned word.
pub(crate) fn word_from_address(address: Address) -> U256 {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    U256::from_be_slice(&word)
}
