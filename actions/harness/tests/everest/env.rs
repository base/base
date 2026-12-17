//! Shared test environment for Base Everest action tests.

use alloy_primitives::{Bytes, U256};
use alloy_signer::SignerSync;
use base_action_harness::{BatcherConfig, DerivationEnv, L2Sequencer, TestRollupConfigBuilder};
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope, Call, TxBase, TxBaseSigned};
use base_test_utils::Account;

/// L2 timestamp where the Everest fork activates in these tests.
pub(crate) const EVEREST_ACTIVATION_TIMESTAMP: u64 = 4;

/// Creates a derivation environment with all forks through Beryl active at genesis and
/// Base Everest active at timestamp 4, so the activation block is L2 block 2.
pub(crate) fn everest_env() -> DerivationEnv {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .through_isthmus()
        .with_jovian_at(0)
        .with_azul_at(0)
        .with_beryl_at(0)
        .with_cobalt_at(EVEREST_ACTIVATION_TIMESTAMP)
        .with_everest_at(EVEREST_ACTIVATION_TIMESTAMP)
        .build();
    DerivationEnv::new(rollup_cfg, batcher_cfg)
}

/// Builds a signed EOA-path Base transaction from Alice with a single
/// value-less call to Bob. The sender is recovered from the signature
/// (`sender: None`), and Alice self-pays (`payer: None`).
pub(crate) fn base_tx_user_tx(chain_id: u64, nonce_sequence: u64) -> BaseTxEnvelope {
    let alice = Account::Alice;

    let tx = TxBase {
        chain_id,
        sender: None,
        nonce_key: U256::ZERO,
        nonce_sequence,
        valid_after: 0,
        valid_before: 0,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: 1_000_000_000,
        gas_limit: 200_000,
        account_changes: Vec::new(),
        calls: vec![vec![Call {
            to: Account::Bob.address(),
            value: U256::ZERO,
            data: Bytes::new(),
        }]],
        metadata: Bytes::new(),
        payer: None,
    };

    let signature = alice
        .signer()
        .sign_hash_sync(&tx.sender_signature_hash())
        .expect("test transaction signing must succeed");

    let signed = TxBaseSigned::new(tx, signature.as_bytes().to_vec().into(), Bytes::new());

    signed.into()
}

/// Returns the receipts of `block`, split into its leading deposits and its user transactions.
pub(crate) fn receipts(
    sequencer: &L2Sequencer,
    block: &BaseBlock,
) -> (Vec<BaseReceipt>, Vec<BaseReceipt>) {
    let deposit_count = block
        .body
        .transactions
        .iter()
        .take_while(|tx| matches!(tx, BaseTxEnvelope::Deposit(_)))
        .count();
    let mut receipts = sequencer
        .receipts_at(block.header.number)
        .unwrap_or_else(|| panic!("receipts must exist for L2 block {}", block.header.number));
    let user = receipts.split_off(deposit_count);
    (receipts, user)
}

/// Returns the receipt of the user transaction at `user_tx_index` in `block`.
pub(crate) fn user_tx_receipt(
    sequencer: &L2Sequencer,
    block: &BaseBlock,
    user_tx_index: usize,
) -> BaseReceipt {
    receipts(sequencer, block)
        .1
        .into_iter()
        .nth(user_tx_index)
        .unwrap_or_else(|| panic!("user tx receipt {user_tx_index} must exist"))
}
