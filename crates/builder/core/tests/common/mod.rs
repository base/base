//! Helpers of the mempool soak.

use core::time::Duration;
use std::collections::BTreeMap;

use alloy_consensus::TxEip1559;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxKind, U256};
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::test_utils::sign_base_tx;
use base_common_consensus::BaseTypedTransaction;
use base_mempool_rpc::{ReplicaTx, TransactionValidity, ValidityPredicate};
use reth_node_metrics::recorder::install_prometheus_recorder;

/// One gwei in wei.
const GWEI: u128 = 1_000_000_000;

/// A transfer of one wei to `to`, with a max priority fee of `max_priority_fee_per_gas_gwei` gwei per gas, with
/// `validity`.
pub(crate) fn transfer(
    signer: &PrivateKeySigner,
    chain_id: u64,
    nonce: u64,
    max_priority_fee_per_gas_gwei: u128,
    to: Address,
    validity: Vec<ValidityPredicate>,
) -> ReplicaTx {
    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit: 21_000,
        max_fee_per_gas: GWEI + max_priority_fee_per_gas_gwei * GWEI,
        max_priority_fee_per_gas: max_priority_fee_per_gas_gwei * GWEI,
        to: TxKind::Call(to),
        value: U256::from(1),
        ..Default::default()
    };
    let tx = sign_base_tx(signer, BaseTypedTransaction::Eip1559(tx)).expect("signs");
    ReplicaTx {
        sender: signer.address(),
        raw: tx.encoded_2718().into(),
        validity: TransactionValidity { validity, validity_signature: None },
    }
}

/// The node's metric series starting with `prefix`.
pub(crate) fn series(prefix: &str) -> BTreeMap<String, f64> {
    let text = install_prometheus_recorder().handle().render();
    text.lines()
        .filter(|line| line.starts_with(prefix))
        .filter_map(|line| {
            let (series, value) = line.rsplit_once(' ')?;
            Some((series.to_owned(), value.parse().ok()?))
        })
        .collect()
}

/// The `p`th percentile of `samples`, sorted, or zero if there are none.
pub(crate) fn percentile(samples: &[Duration], p: f64) -> Duration {
    let index = (samples.len().saturating_sub(1) as f64 * p / 100.0) as usize;
    samples.get(index).copied().unwrap_or_default()
}
