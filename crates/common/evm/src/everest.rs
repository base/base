use alloy_evm::Database;
use alloy_primitives::{Address, Bytes};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_precompiles::NonceManagerStorage;
use revm::{DatabaseCommit, primitives::HashMap, state::Bytecode};

/// Single-byte code stub planted on otherwise code-less Base transaction system accounts.
///
/// `0xEF` is the EIP-3541 reserved prefix: it can never be produced by a normal
/// `CREATE`/`CREATE2` deployment, so it is an unambiguous "this is a protocol
/// system account" sentinel. Its only job is to give the account a non-empty
/// code hash; the address is still serviced by the native precompile, not by
/// executing this byte.
const SYSTEM_ACCOUNT_STUB: [u8; 1] = [0xEF];

/// Code-less Base transaction system accounts that hold persistent storage but carry no
/// code on any chain, and therefore must be made non-empty so EIP-161
/// end-of-block state clearing does not reap them together with their storage.
///
/// Only the [`NonceManager`](NonceManagerStorage) qualifies: it persists the 2D
/// nonce channels in the state trie while never being a deployed contract. The
/// transaction-context precompile (`0x8130…aa02`) uses transient storage only
/// (cleared every transaction, never trie-resident) so it needs no stub.
const CODELESS_SYSTEM_ACCOUNTS: [Address; 1] = [NonceManagerStorage::ADDRESS];

/// The Everest upgrade enables Base transactions. The enshrined execution path writes
/// persistent state (e.g. 2D nonce channels) to system accounts that hold
/// storage but carry no code, leaving them EIP-161-"empty" and liable to be
/// reaped — discarding that storage — by end-of-block state clearing.
///
/// This issues an irregular state transition at the Everest activation that
/// force-deploys a one-byte code stub onto those accounts, mirroring the Canyon
/// create2-deployer transition in [`ensure_create2_deployer`]. Once an account
/// has code it is no longer EIP-161-empty and survives clearing.
///
/// The stub is only planted on an account that has no code yet, so it never
/// overwrites a real deployment, and it is idempotent: it fires on the first
/// Everest block and is a no-op thereafter.
///
/// [`ensure_create2_deployer`]: crate::ensure_create2_deployer
pub fn ensure_base_tx_system_accounts<DB>(
    chain_spec: impl Upgrades,
    timestamp: u64,
    db: &mut DB,
) -> Result<(), DB::Error>
where
    DB: Database + DatabaseCommit,
{
    if !chain_spec.is_feature_active_at_timestamp(BaseFeature::NativeNonceManager, timestamp) {
        return Ok(());
    }

    let stub = Bytecode::new_legacy(Bytes::from_static(&SYSTEM_ACCOUNT_STUB));
    let stub_hash = stub.hash_slow();

    let mut updates = HashMap::default();
    for address in CODELESS_SYSTEM_ACCOUNTS {
        let acc_info = db.basic(address)?.unwrap_or_default();

        // Skip if the account already carries code (real deployment, or the stub
        // planted on a previous block); only an empty-code account needs it.
        if !acc_info.is_empty_code_hash() {
            continue;
        }

        // Convert before planting the stub: `Account::from` records its input as the original
        // info, and a state hook (reth's state-root task) ignores accounts whose info equals it.
        let mut revm_acc: revm::state::Account = acc_info.into();
        revm_acc.info.code_hash = stub_hash;
        revm_acc.info.code = Some(stub.clone());
        revm_acc.mark_touch();
        updates.insert(address, revm_acc);
    }

    if !updates.is_empty() {
        db.commit(updates);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base_common_genesis::{BaseUpgrade, RollupConfig};
    use revm::{
        Database as _,
        database::{InMemoryDB, State},
        state::{AccountInfo, EvmState},
    };

    use super::*;

    const ADDR: Address = NonceManagerStorage::ADDRESS;

    /// The commit must hand a state hook (reth's state-root task) an account whose info differs
    /// from its original info. The task drops touched accounts with `info == original_info`, so
    /// otherwise the stub is in the block's state but missing from the task's state root.
    #[test]
    fn state_hook_sees_stub_as_a_changed_account() {
        let seen: Arc<Mutex<Vec<EvmState>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let mut db = State::builder().with_database(InMemoryDB::default()).build();
        db.set_state_hook(Some(Box::new(move |state: EvmState| sink.lock().unwrap().push(state))));

        ensure_base_tx_system_accounts(everest(Some(0)), 100, &mut db).unwrap();

        let seen = seen.lock().unwrap();
        let acc = seen.iter().find_map(|s| s.get(&ADDR)).expect("hook must see the system account");
        assert!(acc.is_touched());
        assert!(!acc.info.is_empty_code_hash(), "hook must see the stub");
        assert!(acc.original_info().is_empty_code_hash(), "original info must predate the stub");
        assert_ne!(acc.info, acc.original_info(), "hook must see the stub as a change");
    }

    /// Everest active: the code-less nonce manager is given the `0xEF` stub so it
    /// is no longer EIP-161-empty.
    #[test]
    fn everest_active_plants_stub_on_codeless_system_account() {
        let mut db = InMemoryDB::default();

        ensure_base_tx_system_accounts(everest(Some(0)), 100, &mut db).unwrap();

        let acc = db.basic(ADDR).unwrap().expect("system account must exist");
        assert!(!acc.is_empty_code_hash(), "the stub must give the account a non-empty code hash");
        assert_eq!(
            acc.code.as_ref().map(Bytecode::original_bytes),
            Some(Bytes::from_static(&SYSTEM_ACCOUNT_STUB)),
        );
    }

    /// Everest inactive: nothing is planted.
    #[test]
    fn everest_inactive_is_a_noop() {
        let mut db = InMemoryDB::default();

        ensure_base_tx_system_accounts(everest(None), 100, &mut db).unwrap();

        assert!(db.basic(ADDR).unwrap().is_none(), "no system account should be materialized");
    }

    /// An account that already has code (a real deployment) is left untouched.
    #[test]
    fn existing_code_is_not_overwritten() {
        let mut db = InMemoryDB::default();
        let real = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00]));
        db.insert_account_info(
            ADDR,
            AccountInfo {
                code_hash: real.hash_slow(),
                code: Some(real.clone()),
                ..Default::default()
            },
        );

        ensure_base_tx_system_accounts(everest(Some(0)), 100, &mut db).unwrap();

        let acc = db.basic(ADDR).unwrap().unwrap();
        assert_eq!(acc.code_hash, real.hash_slow(), "a real deployment must not be overwritten");
    }

    fn everest(timestamp: Option<u64>) -> RollupConfig {
        let mut config = RollupConfig::default();
        if let Some(timestamp) = timestamp {
            config.set_upgrade_activation_timestamp(BaseUpgrade::Everest, timestamp);
        }
        config
    }
}
