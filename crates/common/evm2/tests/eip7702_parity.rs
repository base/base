//! Tests the EIP-7702 set-code transaction fork gate and delegation across Base forks.

use alloy_consensus::{TxEip7702, transaction::Recovered};
use alloy_eips::eip7702::{Authorization, SignedAuthorization};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use base_common_evm2::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope};
use base_common_genesis::{BaseFeature, BaseUpgrade};
use evm2::{Evm, env::BlockEnv, ethereum::TxEnvelope, evm::InMemoryDB, registry::HandlerError};

const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const AUTHORITY: Address = Address::repeat_byte(0x44);
const DELEGATE: Address = Address::with_last_byte(1);
const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 100_000;

/// The observable outcome of an accepted set-code transaction.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    success: bool,
    gas_used: u64,
    sender_nonce: u64,
    authority_code_hash: B256,
}

fn authorization() -> Authorization {
    Authorization { chain_id: U256::from(CHAIN_ID), address: DELEGATE, nonce: 0 }
}

const fn enveloped() -> Bytes {
    Bytes::from_static(&[0x04])
}

/// The code hash of an EIP-7702 delegation designator (`0xef0100 || DELEGATE`).
fn delegation_code_hash() -> B256 {
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(DELEGATE.as_slice());
    keccak256(designator)
}

/// Runs the set-code transaction through evm2 at `upgrade`, committing its state.
fn run_evm2(upgrade: BaseUpgrade) -> Result<Outcome, HandlerError> {
    let spec = BaseSpecId::new(upgrade);
    let mut evm = Evm::new(
        spec,
        BlockEnv::<BaseEvmTypes>::default(),
        BaseEvmTypes::tx_registry(spec),
        InMemoryDB::default(),
        BaseEvmTypes::precompiles(spec),
    );
    let tx = TxEip7702 {
        chain_id: CHAIN_ID,
        gas_limit: GAS_LIMIT,
        to: TARGET,
        authorization_list: vec![SignedAuthorization::new_unchecked(
            authorization(),
            0,
            U256::ZERO,
            U256::ZERO,
        )],
        ..Default::default()
    };
    let inner =
        TxEnvelope::Eip7702(evm2::ethereum::LazyTxEip7702::from_cached_recovered_authorizations(
            tx,
            vec![Some(AUTHORITY)],
        ));
    let envelope = BaseTxEnvelope::standard(inner, enveloped());
    let result = evm.transact(&Recovered::new_unchecked(envelope, SENDER))?.commit();

    let mut info = |address| evm.state_mut().account_info_untracked(&address).unwrap();
    Ok(Outcome {
        success: result.status,
        gas_used: result.tx_gas_used(),
        sender_nonce: info(SENDER).map(|i| i.nonce).unwrap_or_default(),
        authority_code_hash: info(AUTHORITY).map(|i| i.code_hash).unwrap_or_default(),
    })
}

#[test]
fn set_code_transaction_fork_gate() {
    for upgrade in BaseUpgrade::EXECUTION_VARIANTS {
        let evm2 = run_evm2(upgrade);

        if (upgrade as u8) < (BaseUpgrade::Isthmus as u8) {
            assert!(
                matches!(evm2, Err(HandlerError::UnsupportedTransactionType(4))),
                "evm2 must reject type 4 as unsupported at {upgrade:?}, got {evm2:?}",
            );
        } else {
            let evm2 = evm2.unwrap_or_else(|e| panic!("evm2 rejected type 4 at {upgrade:?}: {e}"));
            assert!(evm2.success, "set-code tx must succeed at {upgrade:?}");
            assert_eq!(
                evm2.authority_code_hash,
                delegation_code_hash(),
                "delegation must be applied at {upgrade:?}",
            );
            assert_eq!(evm2.sender_nonce, 1);
            // Intrinsic gas (21,000) + 1 authorization for an empty authority (25,000).
            let expected_gas = if upgrade.is_feature_enabled(BaseFeature::GasLimitBilling) {
                GAS_LIMIT
            } else {
                46_000
            };
            assert_eq!(evm2.gas_used, expected_gas, "unexpected gas_used at {upgrade:?}");
        }
    }
}
