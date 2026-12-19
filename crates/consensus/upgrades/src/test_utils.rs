//! Test utilities for the `base-consensus-upgrades` crate.

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256};
use base_common_consensus::TxDeposit;
use base_common_evm2::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope};
use base_common_genesis::BaseUpgrade;
use evm2::{Evm, env::BlockEnv, evm::InMemoryDB};

/// Runs an upgrade deposit transaction that deploys a contract in an in-memory EVM, and checks that
/// the contract deploys to the expected address and with the expected codehash.
pub fn check_deployment_code(
    deployment_tx: TxDeposit,
    expected_address: Address,
    expected_code_hash: B256,
) {
    let spec = BaseSpecId::new(BaseUpgrade::Jovian);
    let mut evm = Evm::new(
        spec,
        BlockEnv::<BaseEvmTypes>::default(),
        BaseEvmTypes::tx_registry(spec),
        InMemoryDB::default(),
        BaseEvmTypes::precompiles(spec),
    );

    let sender = deployment_tx.from;
    let tx = Recovered::new_unchecked(BaseTxEnvelope::Deposit(deployment_tx), sender);
    let res = evm.transact(&tx).expect("Failed to run deployment transaction").commit();

    assert!(res.status, "Failed to deploy contract: {res:?}");
    let address = res.created_address.expect("Contract deployed to the zero address");
    assert_eq!(address, expected_address, "Contract deployed to an unexpected address");

    let info = evm
        .state_mut()
        .account_info_untracked(&address)
        .expect("Failed to read deployed account info")
        .expect("Account does not exist");
    assert_eq!(info.code_hash, expected_code_hash);
}
